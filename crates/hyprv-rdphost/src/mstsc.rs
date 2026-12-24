//! The parts of the Remote Desktop control's COM interfaces that the host uses.
//!
//! Each method is called through its vtable slot. The numbers never change for a
//! published interface, and a test compares them with the installed control.

use std::{ffi::c_void, marker::PhantomData, mem::transmute};

use windows::{
    Win32::{Foundation::VARIANT_BOOL, System::Variant::VARIANT},
    core::{BSTR, GUID, HRESULT, IUnknown, Interface, Result},
};

use crate::output::log;

/// A string argument, still owned by the caller.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct Text<'a>(*const c_void, PhantomData<&'a BSTR>);

impl<'a> From<&'a BSTR> for Text<'a> {
    fn from(text: &'a BSTR) -> Self {
        // SAFETY: a BSTR is one pointer.
        Self(unsafe { std::mem::transmute_copy(text) }, PhantomData)
    }
}

macro_rules! interface {
    ($name:ident $iid:literal { $($slot:literal $method:ident($($arg:ident: $ty:ty),*);)* }) => {
        pub struct $name(IUnknown);

        #[allow(non_snake_case, clippy::too_many_arguments)]
        impl $name {
            pub const IID: GUID = GUID::from_u128($iid);
            #[cfg(test)]
            const METHODS: &[(usize, &str, &[tests::VarType])] = &[
                $(($slot, stringify!($method), &[$(<$ty as tests::Argument>::TYPE),*])),*
            ];

            pub fn of(object: &IUnknown) -> Result<Self> {
                let mut found = None::<IUnknown>;
                // SAFETY: on success the pointer is an owned interface, and all of them
                // start with IUnknown.
                unsafe {
                    object
                        .query(&Self::IID, (&raw mut found).cast())
                        .ok()?;
                }
                found.map(Self).ok_or_else(|| windows::Win32::Foundation::E_POINTER.into())
            }

            $(
                /// A failure is logged.
                pub unsafe fn $method(&self, $($arg: $ty),*) -> Result<()> {
                    type Method = unsafe extern "system" fn(*mut c_void $(, $ty)*) -> HRESULT;
                    let this = self.0.as_raw();
                    let result = unsafe {
                        let vtable = *this.cast::<*const *const c_void>();
                        transmute::<*const c_void, Method>(*vtable.add($slot))(this $(, $arg)*)
                    };
                    result.ok().inspect_err(|e| {
                        log!("[host] {} failed: 0x{:08x}", stringify!($method), e.code().0);
                    })
                }
            )*
        }
    };
}

interface!(IMsRdpClient9 0x28904001_04b6_436c_a55b_0af1a0883dc9 {
    7 put_Server(value: Text<'_>);
    18 put_DesktopWidth(value: i32);
    19 get_DesktopWidth(value: *mut i32);
    20 put_DesktopHeight(value: i32);
    21 get_DesktopHeight(value: *mut i32);
    33 Connect();
    34 Disconnect();
    37 put_ColorDepth(value: i32);
    40 get_SecuredSettings2(value: *mut Option<IUnknown>);
    41 get_ExtendedDisconnectReason(value: *mut i32);
    54 GetErrorDescription(reason: u32, extended_reason: u32, text: *mut BSTR);
    57 get_AdvancedSettings7(value: *mut Option<IUnknown>);
    69 UpdateSessionDisplaySettings(
        width: ULong,
        height: ULong,
        physical_width: ULong,
        physical_height: ULong,
        orientation: ULong,
        desktop_scale: ULong,
        device_scale: ULong
    );
});

interface!(IMsRdpClientAdvancedSettings6 0x222c4b5d_45d9_4df0_a7c6_60cf9089d285 {
    104 put_SmartSizing(value: VARIANT_BOOL);
    121 put_RedirectDrives(value: VARIANT_BOOL);
    123 put_RedirectPrinters(value: VARIANT_BOOL);
    125 put_RedirectPorts(value: VARIANT_BOOL);
    127 put_RedirectSmartCards(value: VARIANT_BOOL);
    139 put_EnableAutoReconnect(value: VARIANT_BOOL);
    147 put_AuthenticationLevel(value: u32);
    149 put_RedirectClipboard(value: VARIANT_BOOL);
    151 put_AudioRedirectionMode(value: u32);
});

interface!(IMsRdpClientAdvancedSettings7 0x26036036_4010_4578_8091_0db9a1edf9c3 {
    35 put_RDPPort(value: i32);
    117 put_GrabFocusOnConnect(value: VARIANT_BOOL);
    166 put_AuthenticationServiceClass(value: Text<'_>);
    168 put_PCB(value: Text<'_>);
    178 put_AudioCaptureRedirectionMode(value: VARIANT_BOOL);
});

interface!(IMsRdpClientSecuredSettings 0x605befcf_39c1_45cc_a811_068fb7be346d {
    13 put_KeyboardHookMode(value: i32);
});

interface!(IMsRdpClientNonScriptable3 0xb3378d90_0728_45c7_8ed7_b6159fb92219 {
    21 put_NegotiateSecurityLayer(value: VARIANT_BOOL);
    23 put_EnableCredSspSupport(value: VARIANT_BOOL);
});

interface!(IMsRdpClientNonScriptable4 0xf50fa8aa_1c7d_4f59_b15c_a90cacae1fcb {
    47 put_PromptForCredsOnClient(value: VARIANT_BOOL);
});

interface!(IMsRdpExtendedSettings 0x302d8188_0052_4807_806a_362b628f9ac5 {
    3 put_Property(name: Text<'_>, value: *const VARIANT);
});

/// C's `unsigned long`, which the type library tells apart from `unsigned int`.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct ULong(pub u32);

#[cfg(test)]
mod tests {
    use windows::{
        Win32::System::{
            Com::*,
            Ole::{LoadTypeLibEx, REGKIND_NONE},
            Variant::*,
        },
        core::w,
    };

    use super::*;

    pub type VarType = VARENUM;

    pub trait Argument {
        const TYPE: VarType;
    }
    macro_rules! argument {
        ($($ty:ty = $vt:ident;)*) => { $(impl Argument for $ty { const TYPE: VarType = $vt; })* };
    }
    argument! {
        Text<'_> = VT_BSTR;
        VARIANT_BOOL = VT_BOOL;
        i32 = VT_I4;
        u32 = VT_UINT;
        ULong = VT_UI4;
    }
    impl<T> Argument for *mut T {
        const TYPE: VarType = VT_PTR;
    }
    impl<T> Argument for *const T {
        const TYPE: VarType = VT_PTR;
    }

    /// Slot, name with its `put_` or `get_`, and argument types of every method.
    fn installed(library: &ITypeLib, iid: &GUID) -> Vec<(usize, String, Vec<VarType>)> {
        let mut methods = Vec::new();
        unsafe {
            let mut info = library.GetTypeInfoOfGuid(iid).unwrap();
            let attr = info.GetTypeAttr().unwrap();
            let dispatch = (*attr).typekind == TKIND_DISPATCH;
            info.ReleaseTypeAttr(attr);
            if dispatch {
                // The vtable half of a dual interface.
                let half = info.GetRefTypeOfImplType(u32::MAX).unwrap();
                info = info.GetRefTypeInfo(half).unwrap();
            }
            loop {
                let attr = info.GetTypeAttr().unwrap();
                let (functions, bases) = ((*attr).cFuncs, (*attr).cImplTypes);
                info.ReleaseTypeAttr(attr);
                for i in 0..functions.into() {
                    let f = info.GetFuncDesc(i).unwrap();
                    let mut name = BSTR::new();
                    info.GetDocumentation(
                        (*f).memid,
                        Some(&mut name),
                        None,
                        std::ptr::null_mut(),
                        None,
                    )
                    .unwrap();
                    let prefix = match (*f).invkind {
                        INVOKE_PROPERTYGET => "get_",
                        INVOKE_PROPERTYPUT => "put_",
                        _ => "",
                    };
                    let types = (0..(*f).cParams as usize)
                        .map(|p| (*(*f).lprgelemdescParam.add(p)).tdesc.vt)
                        .collect();
                    methods.push((
                        (*f).oVft as usize / size_of::<usize>(),
                        format!("{prefix}{name}"),
                        types,
                    ));
                    info.ReleaseFuncDesc(f);
                }
                if bases == 0 {
                    return methods;
                }
                info = info
                    .GetRefTypeInfo(info.GetRefTypeOfImplType(0).unwrap())
                    .unwrap();
            }
        }
    }

    #[test]
    fn slots_match_the_installed_control() {
        let library =
            unsafe { LoadTypeLibEx(w!(r"C:\Windows\System32\mstscax.dll"), REGKIND_NONE).unwrap() };
        macro_rules! check {
            ($($name:ident)*) => { $({
                let found = installed(&library, &$name::IID);
                for &(slot, name, types) in $name::METHODS {
                    let want = (slot, name.to_owned(), types.to_vec());
                    let same_slot: Vec<_> = found.iter().filter(|m| m.0 == slot).collect();
                    assert_eq!(same_slot, [&want], "{}", stringify!($name));
                }
            })* };
        }
        check!(
            IMsRdpClient9
            IMsRdpClientAdvancedSettings6
            IMsRdpClientAdvancedSettings7
            IMsRdpClientSecuredSettings
            IMsRdpClientNonScriptable3
            IMsRdpClientNonScriptable4
            IMsRdpExtendedSettings
        );
    }
}
