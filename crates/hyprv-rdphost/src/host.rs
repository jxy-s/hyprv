//! The window hyprv places over a tab, and the Remote Desktop control inside it.
//!
//! Everything here runs on the main thread and can be re-entered: the control pumps
//! messages inside its own calls.

use std::{
    cell::{Cell, OnceCell},
    mem::transmute,
};

use anyhow::{Context as _, Result};
use hyprv_core::{
    ipc::{DisplaySettings, Request},
    rdp::{LOCAL_VM_PORT, REMOTE_PORT, RdpErrorCode, RdpEvent, RdpFlags, RdpOptions},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH},
        System::{
            Com::{IConnectionPoint, IConnectionPointContainer},
            LibraryLoader::*,
            Variant::VARIANT,
        },
        UI::{Input::KeyboardAndMouse::SetFocus, WindowsAndMessaging::*},
    },
    core::{BOOL, BSTR, GUID, HRESULT, IUnknown, Interface, s, w},
};

use crate::{
    mstsc::*,
    output::{self, log},
    sink::{self, Event},
};

/// `wparam` is a boxed [`Request`].
const WM_REQUEST: u32 = WM_USER + 100;
const WM_PIPE_LOST: u32 = WM_USER + 101;

thread_local! {
    static HOST: OnceCell<&'static Host> = const { OnceCell::new() };
}

pub struct Host {
    child: HWND,
    object: IUnknown,
    rdp: IMsRdpClient9,
    events: IConnectionPoint,
    cookie: u32,
    enhanced: Cell<bool>,
}

/// The top-level window. Any thread can post to it.
#[derive(Clone, Copy)]
pub struct Window(pub HWND);
unsafe impl Send for Window {}

impl Window {
    /// Never shown here: hyprv shows it once it is placed.
    pub fn create() -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: w!("HyprvRdphostHost"),
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                ..Default::default()
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!("hyprv-rdphost"),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                1024,
                768,
                None,
                None,
                Some(instance),
                None,
            )?;
            Ok(Self(window))
        }
    }

    pub fn post(self, request: Request) {
        let request = Box::into_raw(Box::new(request));
        unsafe {
            if PostMessageW(
                Some(self.0),
                WM_REQUEST,
                WPARAM(request as usize),
                LPARAM(0),
            )
            .is_err()
            {
                drop(Box::from_raw(request));
            }
        }
    }

    pub fn pipe_lost(self) {
        unsafe { _ = PostMessageW(Some(self.0), WM_PIPE_LOST, WPARAM(0), LPARAM(0)) };
    }
}

/// Puts the control in `window` and starts listening to it.
pub fn activate(window: Window) -> Result<()> {
    let window = window.0;
    unsafe {
        // The control letterboxes the session unless it fills the window (gotcha #1).
        let mut size = RECT::default();
        GetClientRect(window, &mut size)?;
        let (child, object) = create_control(window, size.right, size.bottom)?;
        let rdp = IMsRdpClient9::of(&object).context("the Remote Desktop control is too old")?;
        let events = object
            .cast::<IConnectionPointContainer>()?
            .FindConnectionPoint(&sink::EVENTS)?;
        let cookie = events.Advise(&sink::sink())?;
        let host = Box::leak(Box::new(Host {
            child,
            object,
            rdp,
            events,
            cookie,
            enhanced: Cell::new(false),
        }));
        HOST.with(|slot| _ = slot.set(host));
        Ok(())
    }
}

/// ATL's stock container, from the copy that is part of Windows.
unsafe fn create_control(parent: HWND, width: i32, height: i32) -> Result<(HWND, IUnknown)> {
    type Init = unsafe extern "system" fn() -> BOOL;
    type GetControl = unsafe extern "system" fn(HWND, *mut Option<IUnknown>) -> HRESULT;
    unsafe {
        let atl = LoadLibraryExW(w!("atl.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        let find = |name| GetProcAddress(atl, name).context("atl.dll is not usable");
        let init: Init = transmute(find(s!("AtlAxWinInit"))?);
        let get_control: GetControl = transmute(find(s!("AtlAxGetControl"))?);
        init().ok()?;
        let child = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AtlAxWin"),
            w!("MsTscAx.MsTscAx.9"),
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            width,
            height,
            Some(parent),
            None,
            None,
            None,
        )
        .context("could not create the Remote Desktop control")?;
        let mut control = None;
        get_control(child, &mut control).ok()?;
        Ok((
            child,
            control.context("there is no Remote Desktop control")?,
        ))
    }
}

/// Call after the message loop ended.
pub fn destroy(window: Window) {
    unsafe {
        if let Some(host) = HOST.with(|slot| slot.get().copied()) {
            _ = host.events.Unadvise(host.cookie);
        }
        _ = DestroyWindow(window.0);
    }
}

pub fn on_event(event: Event) {
    if let Some(host) = HOST.with(|slot| slot.get().copied()) {
        host.on_event(event);
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let host = HOST.with(|slot| slot.get().copied());
    unsafe {
        match message {
            WM_SIZE => {
                if let Some(host) = host {
                    let (width, height) = (lparam.0 & 0xffff, lparam.0 >> 16 & 0xffff);
                    log!("[wnd] size {width}x{height}");
                    _ = MoveWindow(host.child, 0, 0, width as i32, height as i32, true);
                }
            }
            WM_SETFOCUS => {
                if let Some(host) = host {
                    _ = SetFocus(Some(host.child));
                }
            }
            WM_MOUSEACTIVATE => return LRESULT(MA_ACTIVATE as isize),
            WM_REQUEST => {
                let request = *Box::from_raw(wparam.0 as *mut Request);
                if let Some(host) = host {
                    host.on_request(request);
                }
            }
            WM_PIPE_LOST | WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(window, message, wparam, lparam),
        }
    }
    LRESULT(0)
}

impl Host {
    fn on_request(&self, request: Request) {
        match request {
            Request::Connect { options, server } => {
                self.enhanced.set(false);
                log!("[host] connect {server} port={}", options.port);
                self.report(self.connect_remote(&options, &server));
            }
            Request::ConnectLocalVm { vm, options } => {
                self.enhanced
                    .set(options.flags.contains(RdpFlags::ENHANCED_SESSION));
                self.report(self.connect_vm(&options, &vm));
            }
            Request::Disconnect => unsafe { _ = self.rdp.Disconnect() },
            Request::Shutdown => unsafe { PostQuitMessage(0) },
            Request::UpdateSessionDisplaySettings(settings) => self.resize(settings),
            Request::Hello { .. } | Request::Ignored => {}
        }
    }

    fn report(&self, connected: windows::core::Result<()>) {
        match connected {
            Ok(()) => log!("[host] Connect called"),
            Err(_) => output::event(RdpEvent::Error(RdpErrorCode::HostStartupFailed)),
        }
    }

    /// The order of the calls matters: the control silently stalls when the security
    /// settings come before the PCB.
    fn connect_vm(&self, options: &RdpOptions, vm: &GUID) -> windows::core::Result<()> {
        let enhanced = self.enhanced.get();
        let mut pcb = format!("{vm:?}");
        if enhanced {
            pcb.push_str(";EnhancedMode=1");
        }
        log!(
            "[host] connect vm pcb={pcb} {}x{} flags=0x{:x} scale={}",
            options.desktop_width,
            options.desktop_height,
            options.flags.0,
            options.dpi_scale_percent
        );
        let on = VARIANT_TRUE;
        unsafe {
            let (settings, settings7) = self.common(options, "localhost", LOCAL_VM_PORT)?;
            if let Some(settings7) = &settings7 {
                let service = BSTR::from("Microsoft Virtual Console Service");
                _ = settings7.put_AuthenticationServiceClass(Text::from(&service));
                _ = settings.put_AuthenticationLevel(0);
                _ = settings7.put_PCB(Text::from(&BSTR::from(pcb)));
            }
            self.redirect(options, &settings, settings7.as_ref());
            if let Ok(security) = IMsRdpClientNonScriptable3::of(&self.object) {
                _ = security.put_EnableCredSspSupport(on);
                _ = security.put_NegotiateSecurityLayer(VARIANT_FALSE);
            }
            // The control ignores this one unless it is a VT_BOOL.
            self.set("DisableCredentialsDelegation", true.into());
            self.set_scale(options);
            // Without it the sign-in screen has a fixed size in the corner (gotcha #2).
            self.set("EnableFrameBufferRedirection", true.into());
            self.rdp.Connect()
        }
    }

    /// The control asks for the credentials itself. The saved user name is not passed on:
    /// a name without a password fails one sign-in before the prompt (gotcha #43).
    fn connect_remote(&self, options: &RdpOptions, server: &str) -> windows::core::Result<()> {
        unsafe {
            let (settings, settings7) = self.common(options, server, REMOTE_PORT)?;
            _ = settings.put_AuthenticationLevel(0);
            self.redirect(options, &settings, settings7.as_ref());
            if let Ok(security) = IMsRdpClientNonScriptable3::of(&self.object) {
                _ = security.put_EnableCredSspSupport(VARIANT_TRUE);
            }
            match IMsRdpClientNonScriptable4::of(&self.object) {
                Ok(prompt) => _ = prompt.put_PromptForCredsOnClient(VARIANT_TRUE),
                Err(_) => log!("[host] the control can't ask for credentials"),
            }
            self.set_scale(options);
            self.rdp.Connect()
        }
    }

    unsafe fn common(
        &self,
        options: &RdpOptions,
        server: &str,
        default_port: u16,
    ) -> windows::core::Result<(
        IMsRdpClientAdvancedSettings6,
        Option<IMsRdpClientAdvancedSettings7>,
    )> {
        let or = |value: u16, default: u16| i32::from(if value == 0 { default } else { value });
        unsafe {
            _ = self.rdp.put_Server(Text::from(&BSTR::from(server)));
            _ = self.rdp.put_ColorDepth(or(options.color_depth, 32));
            _ = self.rdp.put_DesktopWidth(or(options.desktop_width, 1024));
            _ = self.rdp.put_DesktopHeight(or(options.desktop_height, 768));

            let mut settings = None;
            self.rdp.get_AdvancedSettings7(&mut settings)?;
            let settings = settings.ok_or(E_POINTER)?;
            let settings7 = IMsRdpClientAdvancedSettings7::of(&settings).ok();
            let settings = IMsRdpClientAdvancedSettings6::of(&settings)?;
            _ = settings.put_SmartSizing(VARIANT_FALSE);
            // hyprv reconnects. The control would retry behind its own overlay without
            // telling anyone (gotcha #57).
            _ = settings.put_EnableAutoReconnect(VARIANT_FALSE);
            // Windows-key combinations go to the guest in a window too (gotcha #24).
            let mut keyboard = None;
            if self.rdp.get_SecuredSettings2(&mut keyboard).is_ok()
                && let Some(keyboard) = keyboard
                && let Ok(keyboard) = IMsRdpClientSecuredSettings::of(&keyboard)
            {
                _ = keyboard.put_KeyboardHookMode(1);
            }
            if let Some(settings7) = &settings7 {
                _ = settings7.put_RDPPort(or(options.port, default_port));
                _ = settings7.put_GrabFocusOnConnect(VARIANT_FALSE);
            }
            Ok((settings, settings7))
        }
    }

    unsafe fn redirect(
        &self,
        options: &RdpOptions,
        settings: &IMsRdpClientAdvancedSettings6,
        settings7: Option<&IMsRdpClientAdvancedSettings7>,
    ) {
        let on = |flag| VARIANT_BOOL::from(options.flags.contains(flag));
        unsafe {
            _ = settings.put_AudioRedirectionMode(options.audio_mode as u32);
            _ = settings.put_RedirectDrives(on(RdpFlags::REDIRECT_DRIVES));
            _ = settings.put_RedirectPrinters(on(RdpFlags::REDIRECT_DEVICES));
            _ = settings.put_RedirectPorts(on(RdpFlags::REDIRECT_PORTS));
            _ = settings.put_RedirectSmartCards(on(RdpFlags::REDIRECT_SMART_CARDS));
            _ = settings.put_RedirectClipboard(on(RdpFlags::REDIRECT_CLIPBOARD));
            if let Some(settings7) = settings7 {
                let capture = on(RdpFlags::AUDIO_CAPTURE_REDIRECT);
                _ = settings7.put_AudioCaptureRedirectionMode(capture);
            }
        }
    }

    unsafe fn set_scale(&self, options: &RdpOptions) {
        let desktop = match options.dpi_scale_percent {
            0 => 100,
            scale => u32::from(scale),
        };
        unsafe {
            self.set("DesktopScaleFactor", desktop.into());
            self.set("DeviceScaleFactor", 100u32.into());
        }
    }

    unsafe fn set(&self, name: &str, value: VARIANT) {
        if let Ok(settings) = IMsRdpExtendedSettings::of(&self.object) {
            let set = unsafe { settings.put_Property(Text::from(&BSTR::from(name)), &value) };
            if set.is_err() {
                log!("[host] could not set {name}");
            }
        }
    }

    /// The control refuses this until the guest's display channel is up, which is seconds
    /// after a sign-in. hyprv tries again (gotcha #55).
    fn resize(&self, s: DisplaySettings) {
        let result = unsafe {
            self.rdp.UpdateSessionDisplaySettings(
                ULong(s.width),
                ULong(s.height),
                ULong(s.physical_width_mm),
                ULong(s.physical_height_mm),
                ULong(s.orientation),
                ULong(s.desktop_scale),
                ULong(s.device_scale),
            )
        };
        if result.is_ok() {
            log!(
                "[host] resize {}x{} scale={}",
                s.width,
                s.height,
                s.desktop_scale
            );
        }
    }

    fn on_event(&self, event: Event) {
        let enhanced = self.enhanced.get();
        match event {
            Event::Connecting => {
                log!("[cb] connecting");
                output::event(RdpEvent::Connecting);
            }
            Event::Connected => {
                let (mut width, mut height) = (0, 0);
                unsafe {
                    _ = self.rdp.get_DesktopWidth(&mut width);
                    _ = self.rdp.get_DesktopHeight(&mut height);
                }
                log!("[cb] connected {width}x{height} enhanced={enhanced}");
                output::event(RdpEvent::Connected {
                    enhanced,
                    width: width as u32,
                    height: height as u32,
                });
            }
            Event::LoginComplete => {
                log!("[cb] login complete");
                output::event(RdpEvent::EnhancedReady(enhanced));
            }
            Event::Disconnected(reason) => self.on_disconnected(reason),
            Event::DesktopResized(width, height) => {
                log!("[cb] desktop {width}x{height}");
                output::event(RdpEvent::DesktopResized {
                    width: width as u32,
                    height: height as u32,
                });
            }
        }
    }

    fn on_disconnected(&self, reason: i32) {
        let mut extended_reason = 0;
        unsafe { _ = self.rdp.get_ExtendedDisconnectReason(&mut extended_reason) };
        // 0 to 3 are ordinary ends: a sign-out, a restart, the server closing.
        let fatal = reason > 3;
        let mut description = BSTR::new();
        if fatal {
            unsafe {
                _ = self.rdp.GetErrorDescription(
                    reason as u32,
                    extended_reason as u32,
                    &mut description,
                );
            }
        }
        log!("[cb] disconnected reason={reason} extended={extended_reason} fatal={fatal}");
        output::event(RdpEvent::Disconnected {
            reason,
            extended_reason,
            fatal,
            description: description.to_string(),
        });
    }
}
