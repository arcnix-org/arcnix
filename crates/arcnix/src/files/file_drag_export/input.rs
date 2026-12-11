//! Let the main renderer distinguish OS drags from virtual pointer gestures.
use std::mem::ManuallyDrop;

use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;
use windows::Win32::Foundation::{
    DISP_E_MEMBERNOTFOUND, DISP_E_UNKNOWNNAME, E_NOTIMPL, VARIANT_FALSE, VARIANT_TRUE,
};
use windows::Win32::System::Com::{
    DISPATCH_FLAGS, DISPATCH_PROPERTYGET, DISPPARAMS, EXCEPINFO, IDispatch, IDispatch_Impl,
    ITypeInfo,
};
use windows::Win32::System::Variant::{
    VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_DISPATCH, VariantClear,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::core::{GUID, PCWSTR, implement, w};

pub(super) fn install(view: &ICoreWebView2) -> windows::core::Result<()> {
    let dispatch: IDispatch = DragInput.into();
    let mut object = variant(
        VT_DISPATCH,
        VARIANT_0_0_0 {
            pdispVal: ManuallyDrop::new(Some(dispatch)),
        },
    );
    unsafe {
        let installed = view.AddHostObjectToScript(w!("arcnixDrag"), &mut object);
        let _ = VariantClear(&mut object);
        installed
    }
}

fn variant(tag: VARENUM, value: VARIANT_0_0_0) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: tag,
                Anonymous: value,
                ..Default::default()
            }),
        },
    }
}

#[implement(IDispatch)]
struct DragInput;

impl IDispatch_Impl for DragInput_Impl {
    fn GetTypeInfoCount(&self) -> windows::core::Result<u32> {
        Ok(0)
    }

    fn GetTypeInfo(&self, _: u32, _: u32) -> windows::core::Result<ITypeInfo> {
        Err(E_NOTIMPL.into())
    }

    fn GetIDsOfNames(
        &self,
        _: *const GUID,
        names: *const PCWSTR,
        count: u32,
        _: u32,
        id: *mut i32,
    ) -> windows::core::Result<()> {
        if count != 1
            || names.is_null()
            || id.is_null()
            || !unsafe { (*names).to_string() }
                .is_ok_and(|name| name.eq_ignore_ascii_case("leftButton"))
        {
            return Err(DISP_E_UNKNOWNNAME.into());
        }
        unsafe { id.write(1) };
        Ok(())
    }

    fn Invoke(
        &self,
        id: i32,
        _: *const GUID,
        _: u32,
        flags: DISPATCH_FLAGS,
        _: *const DISPPARAMS,
        result: *mut VARIANT,
        _: *mut EXCEPINFO,
        _: *mut u32,
    ) -> windows::core::Result<()> {
        if id != 1 || !flags.contains(DISPATCH_PROPERTYGET) || result.is_null() {
            return Err(DISP_E_MEMBERNOTFOUND.into());
        }
        let pressed = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } < 0;
        let value = if pressed { VARIANT_TRUE } else { VARIANT_FALSE };
        unsafe { result.write(variant(VT_BOOL, VARIANT_0_0_0 { boolVal: value })) };
        Ok(())
    }
}
