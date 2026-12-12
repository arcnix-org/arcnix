//! Windows Explorer drag source for a snapshot of the selected remote files.
use std::cell::{Cell, RefCell};
use std::os::windows::ffi::OsStrExt;
use std::rc::Rc;

use glory::wry::shell::{NativeWindow, NativeWindowExtWindows, ShellError};
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;
use windows::Win32::Foundation::{
    DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
    DV_E_FORMATETC, E_FAIL, E_NOTIMPL, GlobalFree, HWND, OLE_E_ADVISENOTSUPPORTED, POINT, S_OK,
};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl,
    IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE,
    DoDragDrop, IDropSource, IDropSource_Impl, OleInitialize, OleUninitialize,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::Shell::{
    DROPFILES, IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetCursorPos, WindowFromPoint,
};
use windows::core::{BOOL, HRESULT, HSTRING, Ref, implement};
use wry::WebViewExtWindows;

use crate::{Action, Ui, file_browser};

mod input;

pub(crate) type Host = Rc<RefCell<Option<ICoreWebView2>>>;

pub(crate) fn install(view: &wry::WebView, slot: &Host) -> Result<(), ShellError> {
    let view = view.webview();
    input::install(&view).map_err(|error| ShellError(error.to_string()))?;
    *slot.borrow_mut() = Some(view);
    Ok(())
}

pub(crate) fn poll(window: &NativeWindow, ui: &Ui, host: &Host) {
    let Some((id, files)) = file_browser::claim_export(ui) else {
        return;
    };
    // HTML dragstart has been canceled. A remote debugger may synthesize
    // dragstart without actually holding the OS mouse button.
    if unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } < 0 {
        let names = files.iter().map(|f| f.name.clone()).collect();
        let (start, go) = async_channel::bounded(1);
        let (reply, result) = async_channel::bounded(1);
        ui.send(Action::ExportDraggedFiles {
            files,
            start: go,
            reply,
        });
        let external = Rc::new(Cell::new(false));
        let stage = Rc::new(RefCell::new(Stage {
            start,
            result,
            directory: None,
            error: None,
        }));
        let data: IDataObject = DragData {
            id,
            names,
            external: external.clone(),
            stage: stage.clone(),
            async_mode: Cell::new(true),
            active: Cell::new(false),
        }
        .into();
        let source: IDropSource = DragSource {
            window: HWND(window.hwnd() as _),
            external,
        }
        .into();
        let mut effect = DROPEFFECT::default();
        unsafe {
            match OleInitialize(None) {
                Ok(()) => {
                    let result = DoDragDrop(
                        &data,
                        &source,
                        DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK,
                        &mut effect,
                    );
                    OleUninitialize();
                    if let Err(error) = result.ok() {
                        ui.error(error.to_string());
                    }
                }
                Err(error) => ui.error(error.to_string()),
            }
        }
        if let Some(error) = stage.borrow_mut().error.take() {
            ui.error(error);
        }
    }
    if let Some(view) = host.borrow().as_ref() {
        let script = HSTRING::from(format!(
            "setTimeout(() => window.arcnixEndNativeFileDrag({id}), 0)"
        ));
        let _ = unsafe { view.ExecuteScript(&script, None) };
    }
}

struct Stage {
    start: async_channel::Sender<()>,
    result: async_channel::Receiver<anyhow::Result<tempfile::TempDir>>,
    directory: Option<tempfile::TempDir>,
    error: Option<String>,
}

#[implement(IDropSource)]
struct DragSource {
    window: HWND,
    external: Rc<Cell<bool>>,
}

impl IDropSource_Impl for DragSource_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        if keys.contains(MK_LBUTTON) {
            return S_OK;
        }
        let mut point = POINT::default();
        let external = unsafe {
            GetCursorPos(&mut point).is_ok()
                && GetAncestor(WindowFromPoint(point), GA_ROOT) != self.window
        };
        self.external.set(external);
        DRAGDROP_S_DROP
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct DragData {
    id: u64,
    names: Vec<String>,
    external: Rc<Cell<bool>>,
    stage: Rc<RefCell<Stage>>,
    async_mode: Cell<bool>,
    active: Cell<bool>,
}

impl IDataObjectAsyncCapability_Impl for DragData_Impl {
    fn SetAsyncMode(&self, enabled: BOOL) -> windows::core::Result<()> {
        self.async_mode.set(enabled.as_bool());
        Ok(())
    }

    fn GetAsyncMode(&self) -> windows::core::Result<BOOL> {
        Ok(self.async_mode.get().into())
    }

    fn StartOperation(&self, _: Ref<IBindCtx>) -> windows::core::Result<()> {
        self.active.set(true);
        Ok(())
    }

    fn InOperation(&self) -> windows::core::Result<BOOL> {
        Ok(self.active.get().into())
    }

    fn EndOperation(&self, _: HRESULT, _: Ref<IBindCtx>, _: u32) -> windows::core::Result<()> {
        self.active.set(false);
        Ok(())
    }
}

fn format(id: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: id,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}

fn medium(initial: Option<DROPFILES>, words: &[u16]) -> windows::core::Result<STGMEDIUM> {
    let offset = initial.as_ref().map_or(0, |_| size_of::<DROPFILES>());
    unsafe {
        let global = GlobalAlloc(GMEM_MOVEABLE, offset + size_of_val(words))?;
        let address = GlobalLock(global).cast::<u8>();
        if address.is_null() {
            let _ = GlobalFree(Some(global));
            return Err(E_FAIL.into());
        }
        if let Some(header) = initial {
            address.cast::<DROPFILES>().write(header);
        }
        std::ptr::copy_nonoverlapping(words.as_ptr(), address.add(offset).cast(), words.len());
        let _ = GlobalUnlock(global);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: global },
            ..Default::default()
        })
    }
}

impl IDataObject_Impl for DragData_Impl {
    fn GetData(&self, request: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        self.QueryGetData(request).ok()?;
        if unsafe { (*request).cfFormat } == CF_UNICODETEXT.0 {
            // Lets the original WebView recognize an in-app drop of its own drag.
            let text = format!("arcnix-file-drag:{}", self.id);
            let words = text.encode_utf16().chain([0]).collect::<Vec<_>>();
            return medium(None, &words);
        }
        if !self.external.get() {
            return Err(DV_E_FORMATETC.into());
        }
        if self.stage.borrow().directory.is_none() {
            let stage = self.stage.borrow();
            if stage.start.try_send(()).is_err() {
                return Err(E_FAIL.into());
            }
            let result = stage.result.clone();
            drop(stage);
            let result = result.recv_blocking();
            let mut stage = self.stage.borrow_mut();
            match result {
                Ok(Ok(directory)) => stage.directory = Some(directory),
                Ok(Err(error)) => {
                    stage.error = Some(format!("无法下载拖出的文件：{error:#}"));
                    return Err(E_FAIL.into());
                }
                Err(_) => return Err(E_FAIL.into()),
            }
        }
        let stage = self.stage.borrow();
        let directory = stage.directory.as_ref().expect("staged drag files");
        let words = self
            .names
            .iter()
            .enumerate()
            .flat_map(|(index, name)| {
                directory
                    .path()
                    .join(index.to_string())
                    .join(name)
                    .as_os_str()
                    .encode_wide()
                    .chain([0])
                    .collect::<Vec<_>>()
            })
            .chain([0])
            .collect::<Vec<_>>();
        medium(
            Some(DROPFILES {
                pFiles: size_of::<DROPFILES>() as u32,
                fWide: true.into(),
                ..Default::default()
            }),
            &words,
        )
    }

    fn QueryGetData(&self, request: *const FORMATETC) -> HRESULT {
        if let Some(request) = unsafe { request.as_ref() }
            && [CF_HDROP.0, CF_UNICODETEXT.0].contains(&request.cfFormat)
            && request.tymed & TYMED_HGLOBAL.0 as u32 != 0
            && request.dwAspect == DVASPECT_CONTENT.0
        {
            return S_OK;
        }
        DV_E_FORMATETC
    }

    fn EnumFormatEtc(&self, direction: u32) -> windows::core::Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe { SHCreateStdEnumFmtEtc(&[format(CF_HDROP.0), format(CF_UNICODETEXT.0)]) }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, output: *mut FORMATETC) -> HRESULT {
        if let Some(output) = unsafe { output.as_mut() } {
            *output = FORMATETC::default();
        }
        DATA_S_SAMEFORMATETC
    }
    fn SetData(
        &self,
        _: *const FORMATETC,
        _: *const STGMEDIUM,
        _: BOOL,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn DAdvise(
        &self,
        _: *const FORMATETC,
        _: u32,
        _: Ref<IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}
