//! Receives the control's events.

use std::{ffi::c_void, ptr};

use windows::{
    Win32::{
        Foundation::{DISP_E_UNKNOWNNAME, E_NOINTERFACE, E_NOTIMPL, S_OK},
        System::{
            Com::{DISPATCH_FLAGS, DISPPARAMS, EXCEPINFO, IDispatch, IDispatch_Vtbl},
            Variant::{VARIANT, VT_I4},
        },
    },
    core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR},
};

use crate::host;

/// What the control's connection point answers to. The type library has another ID for
/// the event interface, and advising on that one fails.
pub const EVENTS: GUID = GUID::from_u128(0x336d5562_efa8_482e_8cb3_c5c0fc7a7db6);

pub enum Event {
    Connecting,
    Connected,
    LoginComplete,
    Disconnected(i32),
    DesktopResized(i32, i32),
}

#[repr(C)]
struct Sink(&'static IDispatch_Vtbl);

static SINK: Sink = Sink(&IDispatch_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: query_interface,
        AddRef: add_ref,
        Release: add_ref,
    },
    GetTypeInfoCount: get_type_info_count,
    GetTypeInfo: get_type_info,
    GetIDsOfNames: get_ids_of_names,
    Invoke: invoke,
});

/// The one sink. It is static, so its reference count means nothing.
pub fn sink() -> IUnknown {
    // SAFETY: SINK has the layout of a COM object with an IDispatch vtable.
    unsafe { IUnknown::from_raw((&raw const SINK).cast_mut().cast()) }
}

unsafe extern "system" fn query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe {
        if [IUnknown::IID, IDispatch::IID, EVENTS].contains(&*iid) {
            *out = this;
            S_OK
        } else {
            *out = ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn add_ref(_: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn get_type_info_count(_: *mut c_void, _: *mut u32) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn get_type_info(
    _: *mut c_void,
    _: u32,
    _: u32,
    _: *mut *mut c_void,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn get_ids_of_names(
    _: *mut c_void,
    _: *const GUID,
    _: *const PCWSTR,
    _: u32,
    _: u32,
    _: *mut i32,
) -> HRESULT {
    DISP_E_UNKNOWNNAME
}

unsafe extern "system" fn invoke(
    _: *mut c_void,
    id: i32,
    _: *const GUID,
    _: u32,
    _: DISPATCH_FLAGS,
    params: *const DISPPARAMS,
    _: *mut VARIANT,
    _: *mut EXCEPINFO,
    _: *mut u32,
) -> HRESULT {
    // Arguments arrive last to first.
    let args = unsafe {
        match params.as_ref() {
            Some(p) if !p.rgvarg.is_null() => {
                std::slice::from_raw_parts(p.rgvarg, p.cArgs as usize)
            }
            _ => &[],
        }
    };
    let int = |from_end: usize| {
        let arg = unsafe { &args.get(from_end)?.Anonymous.Anonymous };
        (arg.vt == VT_I4).then(|| unsafe { arg.Anonymous.lVal })
    };
    let event = match id {
        1 => Event::Connecting,
        2 => Event::Connected,
        3 => Event::LoginComplete,
        4 => Event::Disconnected(int(0).unwrap_or(0)),
        12 => match (int(1), int(0)) {
            (Some(width), Some(height)) => Event::DesktopResized(width, height),
            _ => return S_OK,
        },
        _ => return S_OK,
    };
    host::on_event(event);
    S_OK
}
