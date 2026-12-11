//! Serve a file promised by a Windows Files drag to the main WebView's download manager.
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;

use anyhow::Result;
use glory::wry::shell::ShellError;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2Deferral, ICoreWebView2Environment, ICoreWebView2WebResourceRequestedEventArgs,
};
use webview2_com::{CoTaskMemPWSTR, WebResourceRequestedEventHandler};
use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, S_FALSE, S_OK, STG_E_READFAULT};
use windows::Win32::System::Com::{
    IAgileObject, IAgileObject_Impl, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE,
    STATFLAG, STATSTG, STGC, STGM_READ, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR,
    STREAM_SEEK_END, STREAM_SEEK_SET,
};
use windows::core::{HRESULT, HSTRING, PWSTR, Ref, implement, w};
use wry::WebViewExtWindows;

use crate::{Action, Ui, file_browser};

// The reserved path receives a synchronous 404 from Wry. Our handler can
// replace it for a valid drag without asking Wry to buffer the response body.
const PREFIX: &str = "http://glory.localhost/__glory/arcnix-drag/";

pub(super) fn valid_token(token: &str) -> bool {
    token.len() == 36
        && token.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

pub(crate) struct Request {
    token: String,
    args: ICoreWebView2WebResourceRequestedEventArgs,
    environment: ICoreWebView2Environment,
    deferral: ICoreWebView2Deferral,
}

impl Drop for Request {
    fn drop(&mut self) {
        let _ = unsafe { self.deferral.Complete() };
    }
}

impl Request {
    fn respond(&self, staging: tempfile::TempDir) -> Result<()> {
        let file = File::open(staging.path().join("payload"))?;
        let length = file.metadata()?.len();
        let stream: IStream = StagedFile {
            file: Mutex::new(file),
            length,
            _staging: staging,
        }
        .into();
        let headers = HSTRING::from(format!(
            "Content-Type: application/octet-stream\r\nContent-Disposition: attachment\r\n\
             Content-Length: {length}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff"
        ));
        unsafe {
            let response =
                self.environment
                    .CreateWebResourceResponse(&stream, 200, w!("OK"), &headers)?;
            self.args.SetResponse(&response)?;
        }
        Ok(())
    }
}

pub(crate) fn install(
    view: &wry::WebView,
    requests: async_channel::Sender<Request>,
) -> Result<(), ShellError> {
    let environment = view.environment();
    let handler = WebResourceRequestedEventHandler::create(Box::new(move |_, args| unsafe {
        let Some(args) = args else { return Ok(()) };
        let request = args.Request()?;
        let mut uri = PWSTR::null();
        request.Uri(&mut uri)?;
        let uri = CoTaskMemPWSTR::from(uri).to_string();
        let Some(token) = uri.strip_prefix(PREFIX).filter(|token| valid_token(token)) else {
            return Ok(());
        };
        let mut method = PWSTR::null();
        request.Method(&mut method)?;
        if CoTaskMemPWSTR::from(method).to_string() == "GET" {
            let deferral = args.GetDeferral()?;
            let _ = requests.try_send(Request {
                token: token.to_owned(),
                args,
                environment: environment.clone(),
                deferral,
            });
        }
        Ok(())
    }));
    let mut token = 0;
    unsafe {
        view.webview()
            .add_WebResourceRequested(&handler, &mut token)
    }
    .map_err(|error| ShellError(error.to_string()))
}

pub(crate) fn listen(ui: &Ui) -> glory::ui::Result<async_channel::Sender<Request>> {
    let (tx, rx) = async_channel::bounded::<Request>(1);
    let ui = ui.clone();
    let scope = ui.scope.clone();
    scope.spawn(async move {
        while let Ok(request) = rx.recv().await {
            let Some(file) = file_browser::claim_export(&ui, &request.token) else {
                continue;
            };
            let epoch = ui.state.with(|s| s.epoch);
            let (reply, result) = async_channel::bounded(1);
            ui.send(Action::ExportDraggedFile {
                path: file.path,
                reply,
            });
            let result = result.recv().await;
            if ui.state.with(|s| s.epoch) == epoch {
                let staged = result
                    .map_err(anyhow::Error::from)
                    .and_then(|staged| staged)
                    .and_then(|staged| request.respond(staged));
                if let Err(error) = staged {
                    ui.error(format!("无法下载拖出的文件：{error:#}"));
                }
            }
        }
    })?;
    Ok(tx)
}

/// WebView2 can read this stream on a background thread. The file is fully
/// staged before the response is offered and is deleted when the stream closes.
#[implement(IStream, IAgileObject)]
struct StagedFile {
    file: Mutex<File>,
    length: u64,
    _staging: tempfile::TempDir,
}

impl IAgileObject_Impl for StagedFile_Impl {}

impl ISequentialStream_Impl for StagedFile_Impl {
    fn Read(&self, buffer: *mut c_void, size: u32, bytes_read: *mut u32) -> HRESULT {
        let read = if size == 0 {
            0
        } else {
            if buffer.is_null() {
                return E_INVALIDARG;
            }
            // COM callers can supply uninitialized storage. Read needs an
            // initialized slice, even for a file implementation.
            let out = unsafe {
                let buffer = buffer.cast::<u8>();
                buffer.write_bytes(0, size as usize);
                std::slice::from_raw_parts_mut(buffer, size as usize)
            };
            match self.file.lock().unwrap().read(out) {
                Ok(read) => read as u32,
                Err(_) => return STG_E_READFAULT,
            }
        };
        if !bytes_read.is_null() {
            unsafe { bytes_read.write(read) };
        }
        if read == size { S_OK } else { S_FALSE }
    }

    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        E_NOTIMPL
    }
}

impl IStream_Impl for StagedFile_Impl {
    fn Seek(
        &self,
        offset: i64,
        origin: STREAM_SEEK,
        position: *mut u64,
    ) -> windows::core::Result<()> {
        let seek = match origin {
            STREAM_SEEK_SET if offset >= 0 => SeekFrom::Start(offset as u64),
            STREAM_SEEK_CUR => SeekFrom::Current(offset),
            STREAM_SEEK_END => SeekFrom::End(offset),
            _ => return Err(E_INVALIDARG.into()),
        };
        let offset = self
            .file
            .lock()
            .unwrap()
            .seek(seek)
            .map_err(|_| STG_E_READFAULT)?;
        if !position.is_null() {
            unsafe { position.write(offset) };
        }
        Ok(())
    }

    fn Stat(&self, stat: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
        if stat.is_null() {
            return Err(E_INVALIDARG.into());
        }
        unsafe {
            stat.write(STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.length,
                grfMode: STGM_READ,
                ..Default::default()
            });
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn CopyTo(
        &self,
        _: Ref<IStream>,
        _: u64,
        _: *mut u64,
        _: *mut u64,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}
