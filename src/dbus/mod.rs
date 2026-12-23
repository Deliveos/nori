//! nori's D-Bus services and watchers.
//!
//! nori's long-lived D-Bus connections are built outside any zbus or zruntime `block_on`, so they
//! run on zruntime's runtime that the whole process shares, which a helper thread of zruntime
//! drives. The interface methods and the tasks from [`spawn`] run on that thread, never on the
//! main thread. The main thread waits for D-Bus work with [`block_on`], which only polls the
//! future it is given. Don't call `zbus::block_on` on the main thread: a connection built inside it
//! would run on the main thread's own runtime, and every later call would run that connection's
//! work, interface methods included, on the main thread.

use std::future::Future;

use anyhow::Context as _;
use futures_util::StreamExt as _;
use zbus::fdo::{self, RequestNameFlags, RequestNameReply};
use zbus::names::{UniqueName, WellKnownName};
use zbus::object_server::Interface;
use zbus::{Connection, NoneValue as _};

use crate::niri::State;

pub mod freedesktop_a11y;
pub mod freedesktop_locale1;
pub mod freedesktop_login1;
pub mod freedesktop_screensaver;
pub mod gnome_shell;
pub mod gnome_shell_introspect;
pub mod gnome_shell_screenshot;
pub mod mutter_display_config;
pub mod mutter_service_channel;

#[cfg(feature = "xdp-gnome-screencast")]
pub mod mutter_screen_cast;
#[cfg(feature = "xdp-gnome-screencast")]
use mutter_screen_cast::ScreenCast;

use self::freedesktop_screensaver::ScreenSaver;
use self::gnome_shell_introspect::Introspect;
use self::mutter_display_config::DisplayConfig;
use self::mutter_service_channel::ServiceChannel;

trait Start: Interface {
    async fn start(self, monitor: bool) -> anyhow::Result<Connection>;
}

/// Runs `future` to completion on the calling thread, without running a zruntime runtime there.
///
/// The D-Bus connections that `future` uses keep running on the runtime they were built on. See
/// the module documentation for why this isn't `zbus::block_on`.
pub fn block_on<F: Future>(future: F) -> F::Output {
    async_io::block_on(future)
}

/// Spawns `future` on the runtime that runs nori's D-Bus connections, and lets it run on its own.
pub fn spawn(future: impl Future<Output = ()> + Send + 'static) {
    zruntime::spawn(future).detach();
}

#[derive(Default)]
pub struct DBusServers {
    pub conn_service_channel: Option<Connection>,
    pub conn_display_config: Option<Connection>,
    pub conn_screen_saver: Option<Connection>,
    pub conn_screen_shot: Option<Connection>,
    pub conn_gnome_shell: Option<Connection>,
    pub conn_introspect: Option<Connection>,
    #[cfg(feature = "xdp-gnome-screencast")]
    pub conn_screen_cast: Option<Connection>,
    pub conn_login1: Option<Connection>,
    pub conn_locale1: Option<Connection>,
    pub conn_a11y_manager: Option<Connection>,
}

impl DBusServers {
    pub fn start(state: &mut State, is_session_instance: bool) {
        let _span = tracy_client::span!("DBusServers::start");

        let backend = &state.backend;
        let niri = &mut state.niri;
        let config = niri.config.borrow();

        let mut dbus = Self::default();

        if is_session_instance {
            let (to_niri, from_service_channel) = calloop::channel::channel();
            let service_channel = ServiceChannel::new(to_niri);
            niri.event_loop
                .insert_source(from_service_channel, move |event, _, state| match event {
                    calloop::channel::Event::Msg(new_client) => {
                        state.niri.insert_client(new_client);
                    }
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            dbus.conn_service_channel = try_start(service_channel, false);
        }

        if is_session_instance || config.debug.dbus_interfaces_in_non_session_instances {
            let (to_niri, from_display_config) = calloop::channel::channel();
            let display_config = DisplayConfig::new(to_niri, backend.ipc_outputs());
            niri.event_loop
                .insert_source(from_display_config, move |event, _, state| match event {
                    calloop::channel::Event::Msg(new_conf) => state.on_display_config_msg(new_conf),
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            dbus.conn_display_config = try_start(display_config, is_session_instance);

            let screen_saver = ScreenSaver::new(niri.is_fdo_idle_inhibited.clone());
            dbus.conn_screen_saver = try_start(screen_saver, is_session_instance);

            let (to_niri, from_screenshot) = calloop::channel::channel();
            niri.event_loop
                .insert_source(from_screenshot, move |event, _, state| match event {
                    calloop::channel::Event::Msg(msg) => state.on_screen_shot_msg(msg),
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            let screenshot = gnome_shell_screenshot::Screenshot::new(to_niri);
            dbus.conn_screen_shot = try_start(screenshot, is_session_instance);

            let (to_niri, from_gnome_shell) = calloop::channel::channel();
            niri.event_loop
                .insert_source(from_gnome_shell, move |event, _, state| match event {
                    calloop::channel::Event::Msg(msg) => state.on_gnome_shell_msg(msg),
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            let shell = gnome_shell::Shell::new(to_niri);
            if let Some(x) = try_start(shell.clone(), is_session_instance) {
                dbus.conn_gnome_shell = Some(x);
                niri.gnome_shell = Some(shell);
            }

            let (to_niri, from_introspect) = calloop::channel::channel();
            let (to_introspect, from_niri) = async_channel::unbounded();
            niri.event_loop
                .insert_source(from_introspect, move |event, _, state| match event {
                    calloop::channel::Event::Msg(msg) => {
                        state.on_introspect_msg(&to_introspect, msg)
                    }
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            let introspect = Introspect::new(to_niri, from_niri);
            dbus.conn_introspect = try_start(introspect, is_session_instance);

            #[cfg(feature = "xdp-gnome-screencast")]
            {
                let (to_niri, from_screen_cast) = calloop::channel::channel();
                niri.event_loop
                    .insert_source(from_screen_cast, {
                        move |event, _, state| match event {
                            calloop::channel::Event::Msg(msg) => state.on_screen_cast_msg(msg),
                            calloop::channel::Event::Closed => (),
                        }
                    })
                    .unwrap();
                let screen_cast = ScreenCast::new(backend.ipc_outputs(), to_niri);
                dbus.conn_screen_cast = try_start(screen_cast, is_session_instance);
            }

            let (to_niri, from_a11y) = calloop::channel::channel();
            let (to_a11y, from_niri) = async_channel::unbounded();
            niri.event_loop
                .insert_source(from_a11y, move |event, _, state| match event {
                    calloop::channel::Event::Msg(msg) => state.on_a11y_manager_msg(&to_a11y, msg),
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            let a11y_manager = freedesktop_a11y::Manager::new(to_niri, from_niri);
            match block_on(a11y_manager.start(is_session_instance)) {
                Ok(conn) => {
                    dbus.conn_a11y_manager = Some(conn);
                    niri.a11y_manager = Some(a11y_manager);
                }
                Err(err) => {
                    warn!("error starting a11y manager: {err:?}");
                }
            }
        }

        let (to_niri, from_login1) = calloop::channel::channel();
        niri.event_loop
            .insert_source(from_login1, move |event, _, state| match event {
                calloop::channel::Event::Msg(msg) => state.on_login1_msg(msg),
                calloop::channel::Event::Closed => (),
            })
            .unwrap();
        match block_on(freedesktop_login1::start(to_niri)) {
            Ok(conn) => {
                dbus.conn_login1 = Some(conn);
            }
            Err(err) => {
                warn!("error starting login1 watcher: {err:?}");
            }
        }

        let (to_niri, from_locale1) = calloop::channel::channel();
        niri.event_loop
            .insert_source(from_locale1, move |event, _, state| match event {
                calloop::channel::Event::Msg(msg) => state.on_locale1_msg(msg),
                calloop::channel::Event::Closed => (),
            })
            .unwrap();
        match block_on(freedesktop_locale1::start(to_niri)) {
            Ok(conn) => {
                dbus.conn_locale1 = Some(conn);
            }
            Err(err) => {
                warn!("error starting locale1 watcher: {err:?}");
            }
        }

        niri.dbus = Some(dbus);
    }
}

async fn request_name(conn: &Connection, name: &'static str, monitor: bool) -> zbus::Result<()> {
    if monitor {
        if let Err(err) = start_name_monitor(conn, name).await {
            warn!("error monitoring D-Bus name {name}: {err:?}");
        }
    }

    let flags = RequestNameFlags::ALLOW_REPLACEMENT
        | RequestNameFlags::REPLACE_EXISTING
        | RequestNameFlags::DO_NOT_QUEUE;

    conn.request_name_with_flags(name, flags).await?;
    Ok(())
}

async fn start_name_monitor(conn: &Connection, name: &'static str) -> anyhow::Result<()> {
    let proxy = fdo::DBusProxy::new(conn)
        .await
        .context("error creating a DBusProxy")?;
    let stream = proxy
        .receive_name_owner_changed_with_args(&[(0, name), (2, UniqueName::null_value())])
        .await
        .context("error creating a NameOwnerChanged stream")?;

    spawn(async move {
        if let Err(err) = monitor_name(proxy, stream, name).await {
            warn!("error monitoring D-Bus name {name}: {err:?}");
        }
    });

    Ok(())
}

async fn monitor_name(
    proxy: fdo::DBusProxy<'static>,
    mut stream: fdo::NameOwnerChangedStream,
    name: &'static str,
) -> anyhow::Result<()> {
    let name = WellKnownName::try_from(name).unwrap();
    let flags = RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE;

    while let Some(signal) = stream.next().await {
        let args = signal
            .args()
            .context("error retrieving NameOwnerChanged args")?;

        if args.new_owner().is_some() {
            error!("non-null new_owner should've been filtered out");
            continue;
        }

        match proxy.request_name(name.clone(), flags).await? {
            RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {
                debug!("reacquired D-Bus name {name}");
            }
            RequestNameReply::Exists => {
                trace!("another process acquired D-Bus name {name}");
            }
            RequestNameReply::InQueue => {
                error!("D-Bus name request should not have been queued");
            }
        }
    }

    Ok(())
}

fn try_start<I: Start>(iface: I, monitor: bool) -> Option<Connection> {
    match block_on(iface.start(monitor)) {
        Ok(conn) => Some(conn),
        Err(err) => {
            warn!("error starting {}: {err:?}", I::name());
            None
        }
    }
}
