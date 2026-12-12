//! Windows Explorer drag source for a snapshot of the selected remote files.
use std::cell::{Cell, RefCell};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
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
        let stage = Rc::new(Stage::new(start, result));
        let data: IDataObject = DragData {
            id,
            names,
            external: external.clone(),
            stage: stage.clone(),
            async_mode: Cell::new(true),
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
                    stage.after_drag(result);
                    OleUninitialize();
                    if let Err(error) = result.ok() {
                        ui.error(error.to_string());
                    }
                }
                Err(error) => ui.error(error.to_string()),
            }
        }
        if let Some(error) = stage.error.take() {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Synchronous,
    Asynchronous,
    Finished,
}

struct Stage {
    start: Cell<Option<async_channel::Sender<()>>>,
    result: async_channel::Receiver<anyhow::Result<tempfile::TempDir>>,
    directory: RefCell<Option<tempfile::TempDir>>,
    error: Cell<Option<String>>,
    operation: Cell<Operation>,
}

impl Stage {
    fn new(
        start: async_channel::Sender<()>,
        result: async_channel::Receiver<anyhow::Result<tempfile::TempDir>>,
    ) -> Self {
        Self {
            start: Cell::new(Some(start)),
            result,
            directory: RefCell::default(),
            error: Cell::default(),
            operation: Cell::new(Operation::Synchronous),
        }
    }

    fn request(&self) {
        if let Some(start) = self.start.take() {
            let _ = start.try_send(());
        }
    }

    fn path(&self) -> windows::core::Result<PathBuf> {
        if self.operation.get() == Operation::Finished {
            return Err(E_FAIL.into());
        }
        if let Some(directory) = self.directory.borrow().as_ref() {
            return Ok(directory.path().to_owned());
        }
        self.request();
        // Advertising async capability does not mean the target negotiated
        // it. Only StartOperation permits waiting for a worker response.
        let result = if self.operation.get() == Operation::Asynchronous {
            self.result.recv_blocking().map_err(|_| E_FAIL)?
        } else {
            self.result.try_recv().map_err(|_| {
                self.error.set(Some(
                    "The drop target needs local files immediately. Use Download instead.".into(),
                ));
                E_FAIL
            })?
        };
        let directory = result.map_err(|error| {
            self.error
                .set(Some(format!("无法下载拖出的文件：{error:#}")));
            E_FAIL
        })?;
        self.error.take();
        let path = directory.path().to_owned();
        self.directory.replace(Some(directory));
        Ok(path)
    }

    // A successful async drop can outlive DoDragDrop. EndOperation or the
    // final COM release then owns cleanup, even if no GetData ever arrived.
    fn after_drag(&self, result: HRESULT) {
        if result != DRAGDROP_S_DROP || self.operation.get() != Operation::Asynchronous {
            self.finish();
        }
    }

    fn finish(&self) {
        self.operation.set(Operation::Finished);
        self.start.take();
        // Closing notifies an in-flight worker even if the target keeps its
        // COM reference. Drop both queued and previously handed-out files.
        self.result.close();
        let _ = self.result.try_recv();
        self.directory.take();
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.finish();
    }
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
    stage: Rc<Stage>,
    async_mode: Cell<bool>,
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
        if !self.async_mode.get() || self.stage.operation.get() == Operation::Finished {
            return Err(E_FAIL.into());
        }
        self.stage.operation.set(Operation::Asynchronous);
        self.stage.error.take();
        if self.external.get() {
            self.stage.request();
        }
        Ok(())
    }

    fn InOperation(&self) -> windows::core::Result<BOOL> {
        Ok((self.stage.operation.get() == Operation::Asynchronous).into())
    }

    fn EndOperation(&self, _: HRESULT, _: Ref<IBindCtx>, _: u32) -> windows::core::Result<()> {
        self.stage.finish();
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
        let directory = self.stage.path()?;
        let words = self
            .names
            .iter()
            .enumerate()
            .flat_map(|(index, name)| {
                directory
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

#[cfg(test)]
mod tests {
    use windows::Win32::System::Ole::ReleaseStgMedium;
    use windows::core::Interface;

    use super::*;

    struct Drag {
        data: IDataObject,
        stage: Rc<Stage>,
        external: Rc<Cell<bool>>,
        go: async_channel::Receiver<()>,
        reply: async_channel::Sender<anyhow::Result<tempfile::TempDir>>,
    }

    impl Drag {
        fn new() -> Self {
            let (start, go) = async_channel::bounded(1);
            let (reply, result) = async_channel::bounded(1);
            let stage = Rc::new(Stage::new(start, result));
            let external = Rc::new(Cell::new(false));
            let data: IDataObject = DragData {
                id: 42,
                names: vec!["sample.txt".into()],
                external: external.clone(),
                stage: stage.clone(),
                async_mode: Cell::new(true),
            }
            .into();
            Self {
                data,
                stage,
                external,
                go,
                reply,
            }
        }

        fn get(&self, id: u16) -> windows::core::Result<()> {
            unsafe {
                let mut medium = self.data.GetData(&format(id))?;
                ReleaseStgMedium(&mut medium);
            }
            Ok(())
        }

        fn ready(&self) -> PathBuf {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().to_owned();
            std::fs::create_dir(path.join("0")).unwrap();
            std::fs::write(path.join("0/sample.txt"), b"staged copy").unwrap();
            self.reply.try_send(Ok(directory)).unwrap();
            path
        }
    }

    #[test]
    fn hovering_internal_drops_and_escape_never_start_a_download() {
        let drag = Drag::new();
        drag.get(CF_UNICODETEXT.0).unwrap();
        assert!(drag.get(CF_HDROP.0).is_err());
        drag.stage.after_drag(DRAGDROP_S_CANCEL);
        assert!(drag.go.is_closed() && drag.go.is_empty());
        assert!(drag.reply.is_closed());
    }

    #[test]
    fn synchronous_probe_can_retry_without_blocking_or_starting_a_second_download() {
        for advertised in [true, false] {
            let drag = Drag::new();
            drag.external.set(true);
            let operation = drag.data.cast::<IDataObjectAsyncCapability>().unwrap();
            unsafe { operation.SetAsyncMode(advertised).unwrap() };
            // If a regression blocks in GetData, release it with a worker
            // error so this test fails rather than hanging the test process.
            let (done, wait) = std::sync::mpsc::channel();
            let reply = drag.reply.clone();
            let guard = std::thread::spawn(move || {
                if wait
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .is_err()
                {
                    reply.close();
                }
            });
            assert!(drag.get(CF_HDROP.0).is_err());
            done.send(()).unwrap();
            guard.join().unwrap();
            assert!(drag.stage.error.take().unwrap().contains("Download"));
            drag.go.try_recv().unwrap();
            let path = drag.ready();
            drag.get(CF_HDROP.0).unwrap();
            drag.get(CF_HDROP.0).unwrap();
            assert!(drag.go.is_empty() && path.exists());
            drag.stage.after_drag(DRAGDROP_S_DROP);
            assert!(!path.exists());
        }
    }

    #[test]
    fn asynchronous_target_keeps_staged_files_through_end_operation() {
        let drag = Drag::new();
        drag.external.set(true);
        let operation = drag.data.cast::<IDataObjectAsyncCapability>().unwrap();
        unsafe { operation.StartOperation(None).unwrap() };
        drag.stage.after_drag(DRAGDROP_S_DROP);
        drag.go.try_recv().unwrap();
        let path = drag.ready();
        drag.get(CF_HDROP.0).unwrap();
        assert!(path.exists());
        unsafe {
            assert!(operation.InOperation().unwrap().as_bool());
            operation
                .EndOperation(S_OK, None, DROPEFFECT_COPY.0)
                .unwrap();
            assert!(!operation.InOperation().unwrap().as_bool());
        }
        assert!(!path.exists());
        assert!(drag.get(CF_HDROP.0).is_err());
    }

    #[test]
    fn ending_an_inflight_operation_cancels_the_worker_and_rejects_late_files() {
        let drag = Drag::new();
        drag.external.set(true);
        let operation = drag.data.cast::<IDataObjectAsyncCapability>().unwrap();
        unsafe { operation.StartOperation(None).unwrap() };
        drag.go.try_recv().unwrap();
        drag.stage.after_drag(DRAGDROP_S_DROP);
        assert!(!drag.reply.is_closed());
        unsafe { operation.EndOperation(E_FAIL, None, 0).unwrap() };
        assert!(drag.reply.is_closed());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        assert!(drag.reply.try_send(Ok(directory)).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn abandoned_or_cancelled_operations_discard_unclaimed_results() {
        for cancelled in [true, false] {
            let drag = Drag::new();
            drag.external.set(true);
            let operation = drag.data.cast::<IDataObjectAsyncCapability>().unwrap();
            unsafe { operation.StartOperation(None).unwrap() };
            let path = drag.ready();
            if cancelled {
                drag.stage.after_drag(DRAGDROP_S_CANCEL);
            } else {
                drag.stage.after_drag(DRAGDROP_S_DROP);
                drop(operation);
                drop(drag.data);
                drop(drag.stage);
            }
            assert!(drag.reply.is_closed());
            assert!(!path.exists());
        }
    }
}
