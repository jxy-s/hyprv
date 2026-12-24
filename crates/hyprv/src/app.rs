//! Process-wide state, startup and shutdown.

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail};
use gpui_kit::{prelude::*, *};
use hyprv_core::{
    settings::{self, Settings},
    vm::{OutcomeUnknown, VmEvent, VmManager},
    wmi,
};

use crate::{
    dialogs, menus, session,
    sign::Sign,
    theme,
    workspace::{self, Workspace},
};

/// How long an exiting process waits for its session hosts to sign off.
const EXIT_WAIT: Duration = Duration::from_secs(2);

pub struct Args {
    data_dir: Option<PathBuf>,
    rdphost: Option<PathBuf>,
}

impl Args {
    pub fn parse() -> Result<Self> {
        let mut args = Self {
            data_dir: None,
            rdphost: None,
        };
        let mut it = std::env::args_os().skip(1);
        while let Some(flag) = it.next() {
            let slot = match flag.to_str() {
                Some("--data-dir") => &mut args.data_dir,
                Some("--rdphost") => &mut args.rdphost,
                _ => bail!("Unknown argument {}", flag.display()),
            };
            let value = it
                .next()
                .with_context(|| format!("{} needs a path", flag.display()))?;
            *slot = Some(value.into());
        }
        Ok(args)
    }
}

/// Carries no data: observers re-read their source when it notifies.
pub struct Feed;

#[derive(Clone)]
pub struct WindowEntry {
    pub hwnd: isize,
    pub handle: AnyWindowHandle,
    pub workspace: WeakEntity<Workspace>,
}

pub struct Shell {
    vms: Arc<VmManager>,
    settings: Arc<Settings>,
    pub rdphost: PathBuf,
    pub windows: Vec<WindowEntry>,
    vm_feed: Entity<Feed>,
    settings_feed: Entity<Feed>,
}
impl Global for Shell {}

pub fn vms(cx: &App) -> &Arc<VmManager> {
    &cx.global::<Shell>().vms
}

pub fn settings(cx: &App) -> &Arc<Settings> {
    &cx.global::<Shell>().settings
}

/// Notifies whenever the VM list or the Hyper-V connection may have changed.
pub fn vm_feed(cx: &App) -> Entity<Feed> {
    cx.global::<Shell>().vm_feed.clone()
}

/// Notifies after [`settings_changed`].
pub fn settings_feed(cx: &App) -> Entity<Feed> {
    cx.global::<Shell>().settings_feed.clone()
}

/// Tells every surface that something it may show was changed in `Settings`.
pub fn settings_changed(cx: &mut App) {
    settings_feed(cx).update(cx, |_, cx| cx.notify());
}

/// The window a message without a natural home goes to.
pub fn front_window(cx: &App) -> Option<WindowEntry> {
    let windows = &cx.global::<Shell>().windows;
    cx.active_window()
        .and_then(|active| dialogs::workspace_window(active.window_id(), cx))
        .or_else(|| windows.first().cloned())
}

/// Runs a blocking Hyper-V operation in the background and shows its failure over
/// `window`, titled with the VM's name.
pub fn act(
    guid: &str,
    window: &Window,
    cx: &App,
    op: impl FnOnce(&Arc<VmManager>) -> Result<()> + Send + 'static,
) {
    let vms = vms(cx).clone();
    let name = vms
        .by_guid(guid)
        .map(|vm| vm.element_name)
        .unwrap_or_default();
    let window = window.window_handle();
    let task = cx.background_executor().spawn(async move { op(&vms) });
    cx.spawn(async move |cx| {
        if let Err(e) = task.await {
            hyprv_core::log!("[ui] operation failed: {e:#}");
            let unknown = e.is::<OutcomeUnknown>();
            let title = error_title(&name, unknown);
            let sign = error_sign(unknown);
            cx.update(|cx| dialogs::notice_over(sign, window, title, format!("{e:#}"), cx));
        }
    })
    .detach();
}

fn error_sign(outcome_unknown: bool) -> Sign {
    if outcome_unknown {
        Sign::Warning
    } else {
        Sign::Error
    }
}

fn error_title(vm_name: &str, outcome_unknown: bool) -> String {
    match (vm_name, outcome_unknown) {
        ("", false) => "Virtual machine error".into(),
        ("", true) => "Result unknown".into(),
        (name, false) => format!("{name} \u{2014} operation failed"),
        (name, true) => format!("{name} \u{2014} result unknown"),
    }
}

fn on_vm_event(event: VmEvent, cx: &mut App) {
    match event {
        VmEvent::Changed => {
            let settings = settings(cx);
            for vm in vms(cx).all().iter() {
                if vm.enhanced_session_available {
                    settings.observe_enhanced_support(&vm.guid);
                }
            }
            vm_feed(cx).update(cx, |_, cx| cx.notify());
        }
        VmEvent::Error {
            vm_name,
            message,
            outcome_unknown,
        } => {
            hyprv_core::log!("[ui] {vm_name}: {message}");
            if let Some(window) = front_window(cx) {
                let title = error_title(&vm_name, outcome_unknown);
                let sign = error_sign(outcome_unknown);
                dialogs::notice_over(sign, window.handle, title, message, cx);
            }
        }
    }
}

pub fn run(args: Args) -> Result<()> {
    let dir = match args.data_dir {
        Some(dir) => dir,
        None => settings::default_dir()?,
    };
    let settings = Settings::load(dir);
    hyprv_core::log::init(&settings);
    let rdphost = match args.rdphost {
        Some(path) => path,
        None => std::env::current_exe()
            .context("Couldn't find the folder hyprv runs from")?
            .with_file_name("hyprv-rdphost.exe"),
    };
    wmi::init()?;
    // Connecting to Hyper-V takes a while; GPUI starts meanwhile.
    let vms = std::thread::Builder::new()
        .name("vm-connect".into())
        .spawn(VmManager::start)
        .context("Couldn't start the Hyper-V connection")?;

    let state = settings.clone();
    gpui_kit::application()
        .with_assets(menus::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let Ok(vms) = vms.join() else {
                hyprv_core::log!("[app] the Hyper-V connection thread panicked");
                cx.quit();
                return;
            };
            let events = vms.events();
            let (vm_feed, settings_feed) = (cx.new(|_| Feed), cx.new(|_| Feed));
            cx.set_global(Shell {
                vms,
                settings: state,
                rdphost,
                windows: Vec::new(),
                vm_feed,
                settings_feed,
            });
            theme::init(cx);
            dialogs::init(cx);
            workspace::init(cx);
            workspace::open_primary(cx);
            cx.spawn(async move |cx| {
                while let Ok(event) = events.recv().await {
                    cx.update(|cx| on_vm_event(event, cx));
                }
            })
            .detach();
            // A poll that finished before the subscription raised no event.
            if self::vms(cx).has_first_snapshot() {
                on_vm_event(VmEvent::Changed, cx);
            }
        });

    session::wait_for_hosts(EXIT_WAIT);
    settings.flush();
    Ok(())
}
