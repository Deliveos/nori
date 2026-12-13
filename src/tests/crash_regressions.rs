use niri_config::Config;
use smithay::backend::input::InputTime;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::Element;
use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
use smithay::reexports::wayland_protocols::xdg::shell::client::{xdg_positioner, xdg_surface};
use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1;
use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Anchor;
use smithay::utils::{Logical, Rectangle, Scale};
use smithay::wayland::compositor::{with_states, with_surface_tree_downward, TraversalAction};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::Proxy;

use super::*;
use crate::niri::State;
use crate::render_helpers::opaque_limit::{limit_opaque_regions, MAX_OPAQUE_RECTS_PER_RENDER};
use crate::render_helpers::{RenderCtx, RenderTarget};
use crate::tests::client::{ClientId, LayerConfigureProps};
use crate::utils::output_size;

#[test]
fn layer_on_removed_output_is_forgotten() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));
    let id = f.add_client();

    f.double_roundtrip(id);
    let wl_output = f.client(id).output("headless-2");
    let layer = f
        .client(id)
        .create_layer(Some(&wl_output), Layer::Top, "bar");
    let surface = layer.surface.clone();
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 50)),
        ..Default::default()
    });
    layer.commit();
    f.roundtrip(id);

    let layer = f.client(id).layer(&surface);
    layer.attach_new_buffer();
    layer.set_size(100, 50);
    layer.ack_last_and_commit();
    f.double_roundtrip(id);
    assert_eq!(f.niri().mapped_layer_surfaces.len(), 1);

    let output = f.niri_output(2);
    f.niri().remove_output(&output);
    f.double_roundtrip(id);

    // React to `closed` like waybar does: destroy the layer surface.
    let layer = f.client(id).layer(&surface);
    // (closed event was sent by remove_output)
    layer.layer_surface.destroy();
    layer.surface.destroy();
    f.double_roundtrip(id);

    let left = f.niri().mapped_layer_surfaces.len();
    assert_eq!(left, 0);
}

#[test]
fn clipboard_writes_are_bounded() {
    use std::sync::Arc;
    use std::time::Duration;

    use smithay::reexports::rustix::pipe::pipe;
    use smithay::wayland::selection::{SelectionHandler, SelectionTarget};

    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));

    // Count only the writer threads, since other tests start threads in parallel. The name is
    // "Selection Writer", cut to the 15 bytes that Linux keeps.
    let writers = || {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
            .filter(|comm| comm.trim_end() == "Selection Write")
            .count()
    };

    // A 1 MiB "screenshot" in our clipboard, bigger than a pipe buffer.
    let data: Arc<[u8]> = Arc::from(vec![0u8; 1 << 20].into_boxed_slice());
    let mut readers = Vec::new();
    for _ in 0..200 {
        // What a client does with wl_data_offer.receive: hand us a pipe, then never read it.
        let (r, w) = pipe().unwrap();
        readers.push(r);
        let seat = f.niri().seat.clone();
        f.niri_state().send_selection(
            SelectionTarget::Clipboard,
            "image/png".into(),
            w,
            seat,
            &data,
        );
    }
    std::thread::sleep(Duration::from_millis(500));

    let stuck = writers();
    assert!(stuck < 50, "{stuck} threads stuck writing clipboard data");
}

#[test]
fn assign_workspace_to_removed_output() {
    use crate::protocols::ext_workspace::ExtWorkspaceHandler;

    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));

    let ws_id = f.niri().layout.active_workspace().unwrap().id();
    // ext-workspace keeps only a WeakOutput in the pending Assign action; it still upgrades
    // because the disabled wl_output global holds the Output for 10 more seconds.
    let output = f.niri_output(2);
    f.niri().remove_output(&output);

    // What the queued Assign action does on the client's commit.
    f.niri_state().assign_workspace(ws_id, output);
}

#[test]
fn mru_click_with_pointer_off_all_outputs() {
    use wayland_client::protocol::wl_pointer;

    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));
    let id = f.add_client();

    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(100, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    // Pointer on output 2, then output 2 is unplugged.
    let output2 = f.niri_output(2);
    let geo = f.niri().global_space.output_geometry(&output2).unwrap();
    let pos = smithay::utils::Point::from((geo.loc.x as f64 + 100., geo.loc.y as f64 + 100.));
    f.niri().seat.get_pointer().unwrap().set_location(pos);
    f.niri().remove_output(&output2);
    f.double_roundtrip(id);

    // Alt-Tab, then click without moving.
    f.niri_state().do_action(
        niri_config::Action::MruAdvance {
            direction: niri_config::MruDirection::Forward,
            scope: None,
            filter: None,
        },
        false,
        InputTime::now(),
    );
    assert!(
        f.niri().window_mru_ui.output().is_some(),
        "MRU did not open"
    );

    let client = f.client(id);
    let manager = client.state.virtual_pointer_manager.as_ref().unwrap();
    let vp = manager.create_virtual_pointer(None, &client.qh, ());
    vp.button(0, 0x110, wl_pointer::ButtonState::Pressed);
    vp.frame();
    f.double_roundtrip(id);
}

#[test]
fn huge_output_position_does_not_overflow() {
    let config =
        niri_config::Config::parse_mem(r#"output "headless-1" { position x=2147483000 y=0; }"#)
            .unwrap();
    let mut f = Fixture::with_config(config);
    f.add_output(1, (1920, 1080));
    // A second output with no configured position gets auto-placed to the right.
    f.add_output(2, (1280, 720));
}

#[test]
fn name_first_workspace_on_unfocused_monitor() {
    use niri_config::WorkspaceReference;

    let config = niri_config::Config::parse_mem("layout { empty-workspace-above-first; }").unwrap();
    let mut f = Fixture::with_config(config);
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));

    // Open a window on output 2.
    f.niri_focus_output(2);
    let id = f.add_client();
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(100, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    // Focus output 1, then name output 2's empty top workspace by id (JSON IPC can do this).
    f.niri_focus_output(1);
    let out2 = f.niri_output(2);
    let ws_id = f
        .niri()
        .layout
        .workspaces()
        .find(|(mon, idx, _)| mon.is_some_and(|m| *m.output() == out2) && *idx == 0)
        .map(|(_, _, ws)| ws.id().get())
        .unwrap();
    f.niri()
        .layout
        .set_workspace_name(String::from("foo"), Some(WorkspaceReference::Id(ws_id)));

    // The window closes, then the user goes to "foo" on output 2.
    let window = f.client(id).window(&surface);
    window.xdg_toplevel.destroy();
    window.xdg_surface.destroy();
    window.surface.destroy();
    f.double_roundtrip(id);
    f.niri_complete_animations();
    f.niri_focus_output(2);
    f.niri().layout.switch_workspace(0, true);
    f.niri_complete_animations();
}

/// Writes `data` to an IPC client socket while dispatching niri. Returns what niri replied, up to
/// the first full line, and whether it closed the connection.
fn ipc_exchange(
    f: &mut Fixture,
    client: &mut std::os::unix::net::UnixStream,
    mut data: &[u8],
) -> (Vec<u8>, bool) {
    use std::io::{ErrorKind, Read as _, Write as _};

    let mut reply = Vec::new();
    let mut closed = false;
    for _ in 0..10_000 {
        if !data.is_empty() {
            let len = data.len().min(64 * 1024);
            match client.write(&data[..len]) {
                Ok(n) => data = &data[n..],
                Err(err) if err.kind() == ErrorKind::WouldBlock => (),
                // niri closed the connection; still read what it sent before that.
                Err(_) => {
                    closed = true;
                    data = &[];
                }
            }
        }
        f.state.server.dispatch();

        let mut buf = [0; 4096];
        match client.read(&mut buf) {
            Ok(0) => return (reply, true),
            Ok(n) => reply.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == ErrorKind::WouldBlock => (),
            Err(_) => return (reply, true),
        }
        if data.is_empty() && reply.ends_with(b"\n") {
            return (reply, closed);
        }
    }
    panic!("no reply from niri");
}

#[test]
fn ipc_request_size_is_bounded() {
    use std::os::unix::net::UnixStream;

    let mut f = Fixture::new();
    let (mut client, server) = UnixStream::pair().unwrap();
    client.set_nonblocking(true).unwrap();
    crate::ipc::server::on_new_ipc_client(f.niri_state(), server);

    let version_reply = |reply: &[u8]| reply.starts_with(br#"{"Ok":{"Version""#);

    // A normal request gets its reply.
    let (reply, closed) = ipc_exchange(&mut f, &mut client, b"\"Version\"\n");
    assert!(version_reply(&reply) && !closed, "{reply:?}");

    // So does a valid request over 1 MiB, like a spawn with a long argv.
    let mut request = vec![b' '; 2 << 20];
    request.extend_from_slice(b"\"Version\"\n");
    let (reply, closed) = ipc_exchange(&mut f, &mut client, &request);
    assert!(
        version_reply(&reply) && !closed,
        "{:?}",
        String::from_utf8_lossy(&reply)
    );

    // A request that never ends, like `cat /dev/zero` into the socket. niri must tell the client
    // and drop it rather than buffer all of it.
    let (reply, closed) = ipc_exchange(&mut f, &mut client, &vec![b'a'; 16 << 20]);
    assert!(closed, "IPC client still connected after a 16 MiB request");
    let reply = String::from_utf8_lossy(&reply);
    assert!(
        reply.starts_with(r#"{"Err":"request is longer than"#),
        "{reply}"
    );
}

#[test]
fn negative_popup_positioner_parent_size() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    // smithay stored the parent size unchecked, and building a negative Size fails a debug assert.
    // Now it refuses the size with a protocol error.
    let state = &mut f.client(id).state;
    let xdg_wm_base = state.xdg_wm_base.as_ref().unwrap();
    let positioner = xdg_wm_base.create_positioner(&state.qh, ());
    positioner.set_parent_size(-1, -1);
    let invalid_input = xdg_positioner::Error::InvalidInput as u32;
    assert_protocol_error(&mut f, id, &positioner, invalid_input);
    assert_niri_alive(&mut f);
}

#[test]
fn huge_popup_positioner_values() {
    use smithay::reexports::wayland_protocols::xdg::shell::client::xdg_positioner::{
        self, ConstraintAdjustment, Gravity, XdgPositioner,
    };

    use crate::tests::client::PopupXdgSurface;

    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(100, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    // Positioner values that each overflowed somewhere in the popup placement math.
    let cases: [&dyn Fn(&XdgPositioner); 5] = [
        &|p| {
            p.set_anchor_rect(i32::MAX - 5, i32::MAX - 5, 10, 10);
            p.set_anchor(xdg_positioner::Anchor::BottomRight);
        },
        &|p| p.set_offset(i32::MAX, i32::MAX),
        &|p| {
            p.set_offset(i32::MIN, i32::MIN);
            p.set_gravity(Gravity::TopLeft);
        },
        &|p| {
            p.set_offset(i32::MIN, i32::MIN);
            p.set_constraint_adjustment(ConstraintAdjustment::all());
        },
        &|p| {
            p.set_offset(i32::MAX, i32::MAX);
            p.set_constraint_adjustment(ConstraintAdjustment::all());
        },
    ];

    // Each popup nests in the previous one, so that their positions add up too.
    let mut parent = f.client(id).window(&surface).xdg_surface.clone();
    for configure in cases {
        let state = &mut f.client(id).state;
        let qh = state.qh.clone();
        let xdg_wm_base = state.xdg_wm_base.clone().unwrap();
        let positioner = xdg_wm_base.create_positioner(&qh, ());
        positioner.set_size(10, 10);
        positioner.set_anchor_rect(0, 0, 1, 1);
        configure(&positioner);

        let surface = state.create_surface();
        let xdg_surface = xdg_wm_base.get_xdg_surface(&surface, &qh, PopupXdgSurface);
        let popup = xdg_surface.get_popup(Some(&parent), &positioner, &qh, ());
        surface.commit();
        f.roundtrip(id);

        popup.reposition(&positioner, 1);
        positioner.destroy();
        f.client(id).state.attach_pixel_buffer(&surface);
        surface.commit();
        f.double_roundtrip(id);

        parent = xdg_surface;
    }
}

/// Checks that niri still serves clients, and that it forgot the refused objects of the
/// disconnected one.
fn assert_niri_alive(f: &mut Fixture) {
    let id = f.add_client();
    f.double_roundtrip(id);
    assert_eq!(f.niri().refused_role_objects, []);
}

/// Waits until niri disconnects the client with a protocol error, and checks which one.
fn assert_protocol_error(f: &mut Fixture, id: ClientId, object: &impl Proxy, code: u32) {
    let error = f.wait_for_protocol_error(id);
    let object = object.id();
    assert_eq!(
        (error.object_interface.as_str(), error.object_id, error.code),
        (object.interface().name, object.protocol_id(), code),
        "{error}"
    );
}

#[test]
fn second_toplevel_on_same_xdg_surface() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let state = &mut f.client(id).state;
    let qh = state.qh.clone();
    let xdg_wm_base = state.xdg_wm_base.clone().unwrap();
    let surface = state.create_surface();
    let xdg_surface = xdg_wm_base.get_xdg_surface(&surface, &qh, ());
    let _first = xdg_surface.get_toplevel(&qh, ());
    let _second = xdg_surface.get_toplevel(&qh, ());

    let code = xdg_surface::Error::AlreadyConstructed as u32;
    assert_protocol_error(&mut f, id, &xdg_surface, code);
    assert_niri_alive(&mut f);
}

#[test]
fn second_toplevel_for_mapped_window() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(100, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(id);
    assert_eq!(f.niri().layout.windows().count(), 1);

    // A second xdg_surface for the same wl_surface.
    let state = &mut f.client(id).state;
    let qh = state.qh.clone();
    let xdg_wm_base = state.xdg_wm_base.clone().unwrap();
    let xdg_surface = xdg_wm_base.get_xdg_surface(&surface, &qh, ());
    let _second = xdg_surface.get_toplevel(&qh, ());

    let code = xdg_surface::Error::AlreadyConstructed as u32;
    assert_protocol_error(&mut f, id, &xdg_surface, code);
    assert_niri_alive(&mut f);
}

#[test]
fn second_layer_surface_for_same_surface() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let state = &mut f.client(id).state;
    let qh = state.qh.clone();
    let layer_shell = state.layer_shell.clone().unwrap();
    let surface = state.create_surface();
    let _first = layer_shell.get_layer_surface(&surface, None, Layer::Top, String::new(), &qh, ());
    let second = layer_shell.get_layer_surface(&surface, None, Layer::Top, String::new(), &qh, ());

    let code = zwlr_layer_surface_v1::Error::InvalidSurfaceState as u32;
    assert_protocol_error(&mut f, id, &second, code);
    assert_niri_alive(&mut f);
}

#[test]
fn second_layer_surface_for_mapped_layer() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let layer = f.client(id).create_layer(None, Layer::Top, "bar");
    let surface = layer.surface.clone();
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 50)),
        ..Default::default()
    });
    layer.commit();
    f.roundtrip(id);
    let layer = f.client(id).layer(&surface);
    layer.attach_new_buffer();
    layer.set_size(100, 50);
    layer.ack_last_and_commit();
    f.double_roundtrip(id);
    assert_eq!(f.niri().mapped_layer_surfaces.len(), 1);

    let state = &mut f.client(id).state;
    let qh = state.qh.clone();
    let layer_shell = state.layer_shell.clone().unwrap();
    let second = layer_shell.get_layer_surface(&surface, None, Layer::Top, String::new(), &qh, ());

    let code = zwlr_layer_surface_v1::Error::InvalidSurfaceState as u32;
    assert_protocol_error(&mut f, id, &second, code);
    assert_niri_alive(&mut f);
}

#[test]
fn nul_bytes_in_xkb_names_and_cursor_theme() {
    // KDL strings can contain NUL bytes, and xkbcommon-rs and std::env::set_var() panic on them.
    let config = niri_config::Config::parse_mem(
        r#"
        input {
            keyboard {
                xkb { layout "us\u{0}"; }
            }
        }
        cursor { xcursor-theme "a\u{0}b"; }
        "#,
    )
    .unwrap();
    let mut f = Fixture::with_config(config);
    f.add_output(1, (1920, 1080));

    // On reload too.
    let config = niri_config::Config::parse_mem(
        r#"
        input {
            keyboard {
                xkb { variant "a\u{0}"; }
            }
        }
        cursor { xcursor-theme "c\u{0}d"; }
        "#,
    )
    .unwrap();
    f.niri_state().reload_config(Ok(config));
    f.dispatch();
}

#[test]
fn security_context_with_unusable_listen_fd() {
    use std::os::fd::AsFd as _;
    use std::os::unix::net::UnixStream;

    use smithay::reexports::wayland_protocols::wp::security_context::v1::client::wp_security_context_manager_v1::Error;

    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));

    // A regular file can't be added to epoll. smithay rejects it since it isn't a listening
    // socket; nori would drop such a security context with a warning.
    let id = f.add_client();
    let client = f.client(id);
    let manager = client.state.security_context_manager.clone().unwrap();
    let qh = client.qh.clone();
    let (close_fd, _close_peer) = UnixStream::pair().unwrap();
    let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
    let context = manager.create_listener(file.as_fd(), close_fd.as_fd(), &qh, ());
    context.commit();
    assert_protocol_error(&mut f, id, &manager, Error::InvalidListenFd as u32);

    // accept() on a socket that isn't listening fails with EINVAL, so smithay rejects it as well.
    let id = f.add_client();
    let client = f.client(id);
    let manager = client.state.security_context_manager.clone().unwrap();
    let qh = client.qh.clone();
    let (listen_fd, _peer) = UnixStream::pair().unwrap();
    let context = manager.create_listener(listen_fd.as_fd(), close_fd.as_fd(), &qh, ());
    context.commit();
    assert_protocol_error(&mut f, id, &manager, Error::InvalidListenFd as u32);

    assert_niri_alive(&mut f);
}

#[test]
fn negative_surface_damage() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    // smithay built the damage rectangle unchecked, and building a negative Size fails a debug
    // assert.
    let surface = f.client(id).state.create_surface();
    surface.damage(0, 0, -1, -1);
    surface.commit();
    f.double_roundtrip(id);
}

#[test]
fn negative_text_input_cursor_rectangle() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    // In niri, smithay handles text input requests only while an input method is running, for the
    // focused client.
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let state = &mut f.client(id).state;
    let seat = state.seats.keys().next().unwrap().clone();
    let qh = state.qh.clone();
    let input_method_manager = state.input_method_manager.as_ref().unwrap();
    let _input_method = input_method_manager.get_input_method(&seat, &qh, ());
    let text_input_manager = state.text_input_manager.as_ref().unwrap();
    let text_input = text_input_manager.get_text_input(&seat, &qh, ());
    f.double_roundtrip(id);

    // smithay built the cursor rectangle unchecked, and building a negative Size fails a debug
    // assert.
    text_input.enable();
    text_input.set_cursor_rectangle(0, 0, -1, -1);
    text_input.commit();
    f.double_roundtrip(id);
}

#[test]
fn huge_layer_surface_size() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    // smithay cast the u32 size to i32, so values above i32::MAX wrapped to a negative Size, which
    // fails a debug assert. i32::MAX itself must work too.
    for size in [u32::MAX, i32::MAX as u32] {
        let layer = f.client(id).create_layer(None, Layer::Top, "");
        let surface = layer.surface.clone();
        layer.set_configure_props(LayerConfigureProps {
            size: Some((size, size)),
            ..Default::default()
        });
        layer.commit();
        f.roundtrip(id);
        let layer = f.client(id).layer(&surface);
        layer.attach_new_buffer();
        layer.ack_last_and_commit();
        f.double_roundtrip(id);
    }
}

#[test]
fn virtual_keyboard_keymap_larger_than_its_file() {
    use std::fs::File;
    use std::io::Write as _;
    use std::os::fd::{AsFd as _, OwnedFd};

    use smithay::input::keyboard::xkb;
    use smithay::reexports::rustix::fs::{memfd_create, MemfdFlags};
    use smithay::reexports::wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1;
    use wayland_client::protocol::wl_keyboard::KeymapFormat;

    fn keymap_file(bytes: &[u8]) -> OwnedFd {
        let fd = memfd_create("nori-test-keymap", MemfdFlags::CLOEXEC).unwrap();
        let mut file = File::from(fd);
        file.write_all(bytes).unwrap();
        file.into()
    }

    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let flags = xkb::KEYMAP_COMPILE_NO_FLAGS;
    let keymap = xkb::Keymap::new_from_names(&context, "", "", "us", "", None, flags).unwrap();
    // With the terminating NUL, as clients send it.
    let mut keymap = keymap
        .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
        .into_bytes();
    keymap.push(0);
    let len = u32::try_from(keymap.len()).unwrap();
    let format = KeymapFormat::XkbV1 as u32;

    // The keymap padded with spaces to the 1 MiB limit, and one byte over it.
    const MAX_KEYMAP_SIZE: usize = 1024 * 1024;
    let mut at_limit = keymap[..keymap.len() - 1].to_vec();
    at_limit.resize(MAX_KEYMAP_SIZE, b' ');
    let mut over_limit = at_limit.clone();
    over_limit.push(b' ');

    // smithay mapped `size` bytes of the keymap file, and reading the mapping past the end of a
    // shorter file raised SIGBUS, which killed niri. The size of `u32::MAX` is also above the
    // 1 MiB limit, and the last keymap is a real file over it.
    let keyboard = f.client(id).state.create_virtual_keyboard();
    keyboard.keymap(format, keymap_file(&[]).as_fd(), 4096);
    keyboard.keymap(format, keymap_file(&keymap).as_fd(), len + 4096);
    keyboard.keymap(format, keymap_file(&keymap).as_fd(), u32::MAX);
    let over_limit_len = u32::try_from(over_limit.len()).unwrap();
    keyboard.keymap(format, keymap_file(&over_limit).as_fd(), over_limit_len);
    f.double_roundtrip(id);

    // None of the keymaps was accepted, so the keyboard still has none.
    keyboard.key(0, 30, 1);
    let code = zwp_virtual_keyboard_v1::Error::NoKeymap as u32;
    assert_protocol_error(&mut f, id, &keyboard, code);

    // The same keymap with its real size is accepted: a key gets no protocol error. So is the one
    // padded to the limit, so the one over it was rejected for its size.
    for keymap in [&keymap, &at_limit] {
        let id = f.add_client();
        let keyboard = f.client(id).state.create_virtual_keyboard();
        let len = u32::try_from(keymap.len()).unwrap();
        keyboard.keymap(format, keymap_file(keymap).as_fd(), len);
        keyboard.key(0, 30, 1);
        keyboard.key(0, 30, 0);
        f.double_roundtrip(id);
    }
}

/// Sets an opaque region of `adds` separate 1×1 rects and `subtracts` 1×1 rects between them on
/// `surface`, without committing.
fn set_opaque_region(
    f: &mut Fixture,
    id: ClientId,
    surface: &WlSurface,
    adds: i32,
    subtracts: i32,
) {
    let state = &mut f.client(id).state;
    let region = state
        .compositor
        .as_ref()
        .unwrap()
        .create_region(&state.qh, ());
    for i in 0..adds {
        region.add(i % 50 * 4, i / 50 * 4, 1, 1);
    }
    // Subtracted rects that don't touch the added ones still count toward the limit.
    for i in 0..subtracts {
        region.subtract(i % 50 * 4 + 2, i / 50 * 4 + 2, 1, 1);
    }
    surface.set_opaque_region(Some(&region));
    region.destroy();
}

/// Numbers of opaque pieces that smithay made for the first window's surface, then for its
/// subsurfaces, with the position of each surface relative to its parent.
fn opaque_pieces_and_offsets(f: &mut Fixture) -> Vec<(usize, (i32, i32))> {
    let (_, mapped) = f.niri().layout.windows().next().unwrap();
    let root = mapped.toplevel().wl_surface().clone();
    let mut pieces = Vec::new();
    with_surface_tree_downward(
        &root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |surface, states, _| {
            let data = states.data_map.get::<RendererSurfaceStateUserData>();
            let data = data.unwrap().lock().unwrap();
            // Without a size, smithay reports no opaque pieces at all.
            let view = data.view().expect("surface should have a buffer");
            let count = data.opaque_regions().map_or(0, |pieces| pieces.len());
            pieces.push((*surface != root, count, (view.offset.x, view.offset.y)));
        },
        |_, _, _| true,
    );
    pieces.sort_by_key(|(is_subsurface, _, _)| *is_subsurface);
    pieces
        .into_iter()
        .map(|(_, count, offset)| (count, offset))
        .collect()
}

/// Numbers of opaque pieces that smithay made for the first window's surface, then for its
/// subsurfaces.
fn opaque_pieces(f: &mut Fixture) -> Vec<usize> {
    opaque_pieces_and_offsets(f)
        .into_iter()
        .map(|(count, _)| count)
        .collect()
}

#[test]
fn opaque_region_with_many_rects() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let commit_with_new_buffer = |f: &mut Fixture, adds, subtracts| {
        set_opaque_region(f, id, &surface, adds, subtracts);
        let window = f.client(id).window(&surface);
        window.attach_new_buffer();
        window.commit();
        f.double_roundtrip(id);
        opaque_pieces(f)
    };

    // Up to the limit, the opaque region is used.
    assert_eq!(commit_with_new_buffer(&mut f, 16, 0), [16]);
    // Past it, it's ignored: building its pieces can take a long time, and every frame goes over
    // them.
    assert_eq!(commit_with_new_buffer(&mut f, 17, 0), [0]);
    assert_eq!(commit_with_new_buffer(&mut f, 2000, 0), [0]);
    // Subtracted rects count too.
    assert_eq!(commit_with_new_buffer(&mut f, 10, 6), [10]);
    assert_eq!(commit_with_new_buffer(&mut f, 10, 7), [0]);

    // The client's region stays set: a new buffer without a new region still doesn't use it.
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.commit();
    f.double_roundtrip(id);
    assert_eq!(opaque_pieces(&mut f), [0]);

    // A new size without a new buffer also makes smithay build the pieces again, from a new
    // region too.
    assert_eq!(commit_with_new_buffer(&mut f, 16, 0), [16]);
    set_opaque_region(&mut f, id, &surface, 17, 0);
    let window = f.client(id).window(&surface);
    window.set_size(150, 150);
    window.commit();
    f.double_roundtrip(id);
    assert_eq!(opaque_pieces(&mut f), [0]);

    // A smaller region afterwards is used again.
    assert_eq!(commit_with_new_buffer(&mut f, 2, 0), [2]);
}

/// Opaque pieces that smithay made for the first window's surface.
fn root_opaque_pieces(f: &mut Fixture) -> Vec<Rectangle<i32, Logical>> {
    let (_, mapped) = f.niri().layout.windows().next().unwrap();
    with_states(mapped.toplevel().wl_surface(), |states| {
        let data = states.data_map.get::<RendererSurfaceStateUserData>();
        let data = data.unwrap().lock().unwrap();
        data.opaque_regions()
            .map_or_else(Vec::new, |pieces| pieces.to_vec())
    })
}

#[test]
fn opaque_region_pieces_cover_the_region_once() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    // `(add, x, y, w, h)` for each rect of the region.
    let mut pieces_for = |rects: &[(bool, i32, i32, i32, i32)]| {
        let state = &mut f.client(id).state;
        let region = state
            .compositor
            .as_ref()
            .unwrap()
            .create_region(&state.qh, ());
        for &(add, x, y, w, h) in rects {
            if add {
                region.add(x, y, w, h);
            } else {
                region.subtract(x, y, w, h);
            }
        }
        surface.set_opaque_region(Some(&region));
        region.destroy();
        let window = f.client(id).window(&surface);
        window.attach_new_buffer();
        window.commit();
        f.double_roundtrip(id);
        root_opaque_pieces(&mut f)
    };

    // The pieces don't overlap, and their area is the region's.
    let check = |pieces: &[Rectangle<i32, Logical>], area: i32| {
        for (i, a) in pieces.iter().enumerate() {
            for b in &pieces[i + 1..] {
                assert!(!a.overlaps(*b), "{a:?} overlaps {b:?} in {pieces:?}");
            }
        }
        let sum: i32 = pieces.iter().map(|r| r.size.w * r.size.h).sum();
        assert_eq!(sum, area, "{pieces:?}");
    };

    // smithay's subtract_rects_many_in_place used to skip some rects after cutting others, so an
    // added rect could overlap a piece (#281).
    let pieces = pieces_for(&[
        (true, 2, 4, 2, 2),
        (true, 6, 0, 2, 10),
        (true, 0, 0, 10, 10),
    ]);
    check(&pieces, 100);

    // And an area that the client subtracted could stay opaque.
    let pieces = pieces_for(&[
        (true, 0, 0, 10, 10),
        (false, 2, 4, 2, 2),
        (false, 6, 0, 2, 10),
    ]);
    check(&pieces, 100 - 2 * 2 - 2 * 10);
}

#[test]
fn opaque_region_with_many_rects_on_sync_subsurface() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(200, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    // A synchronized subsurface with a translucent single-pixel buffer, which the viewport makes
    // 200 × 200.
    let state = &mut f.client(id).state;
    let child = state.create_surface();
    let subsurface =
        state
            .subcompositor
            .as_ref()
            .unwrap()
            .get_subsurface(&child, &surface, &state.qh, ());
    let viewport = state
        .viewporter
        .as_ref()
        .unwrap()
        .get_viewport(&child, &state.qh, ());
    viewport.set_destination(200, 200);

    let commit_child = |f: &mut Fixture, adds| {
        set_opaque_region(f, id, &child, adds, 0);
        let state = &mut f.client(id).state;
        let spbm = state.spbm.as_ref().unwrap();
        let buffer = spbm.create_u32_rgba_buffer(0, 0, 0, 0, &state.qh, ());
        child.attach(Some(&buffer), 0, 0);
        child.commit();
        // The subsurface's state applies when the parent commits.
        f.client(id).window(&surface).commit();
        f.double_roundtrip(id);
        opaque_pieces(f)
    };

    assert_eq!(commit_child(&mut f, 16), [0, 16]);
    assert_eq!(commit_child(&mut f, 17), [0, 0]);

    // Moving the subsurface makes smithay build its pieces again, without a commit of the
    // subsurface itself: the parent's commit applies the subsurface's cached state again, with the
    // 17-rect region, which is dropped again.
    subsurface.set_position(10, 10);
    f.client(id).window(&surface).commit();
    f.double_roundtrip(id);
    assert_eq!(
        opaque_pieces_and_offsets(&mut f),
        [(0, (0, 0)), (0, (10, 10))]
    );

    assert_eq!(commit_child(&mut f, 3), [0, 3]);
}

/// Sets an opaque region on the 32 × 32 `surface`: `stripes` added horizontal stripes, one fewer
/// subtracted vertical stripes, then the whole surface. smithay cuts it into 8 pieces for 2
/// stripes and 18 for 3. Doesn't commit.
fn set_striped_opaque_region(f: &mut Fixture, id: ClientId, surface: &WlSurface, stripes: i32) {
    let state = &mut f.client(id).state;
    let region = state
        .compositor
        .as_ref()
        .unwrap()
        .create_region(&state.qh, ());
    for i in 0..stripes {
        region.add(0, i * 4, 32, 2);
    }
    for i in 0..stripes - 1 {
        region.subtract(i * 4 + 2, 0, 2, 32);
    }
    region.add(0, 0, 32, 32);
    surface.set_opaque_region(Some(&region));
    region.destroy();
}

/// Adds `n` synchronized 32 × 32 subsurfaces with opaque regions of `stripes` stripes on top of
/// `parent`, side by side, and commits `parent`.
fn add_striped_subsurfaces(
    f: &mut Fixture,
    id: ClientId,
    parent: &WlSurface,
    n: i32,
    stripes: i32,
) {
    for i in 0..n {
        let state = &mut f.client(id).state;
        let child = state.create_surface();
        let subsurface =
            state
                .subcompositor
                .as_ref()
                .unwrap()
                .get_subsurface(&child, parent, &state.qh, ());
        subsurface.set_position(i % 40 * 36, i / 40 * 36);
        let viewport = state
            .viewporter
            .as_ref()
            .unwrap()
            .get_viewport(&child, &state.qh, ());
        viewport.set_destination(32, 32);
        set_striped_opaque_region(f, id, &child, stripes);
        // smithay uses the opaque region only for buffers with alpha.
        let state = &mut f.client(id).state;
        let spbm = state.spbm.as_ref().unwrap();
        let buffer = spbm.create_u32_rgba_buffer(0, 0, 0, 0, &state.qh, ());
        child.attach(Some(&buffer), 0, 0);
        child.commit();
        // Keep the socket from filling up.
        if i % 100 == 99 {
            f.roundtrip(id);
        }
    }
    // The subsurfaces' state applies when the parent commits.
    f.client(id).window(parent).commit();
    f.double_roundtrip(id);
}

/// Number of opaque rectangles that `elements` report at `scale`.
fn opaque_rects(elements: &[impl Element], scale: Scale<f64>) -> usize {
    elements
        .iter()
        .map(|elem| elem.opaque_regions(scale).len())
        .sum()
}

/// Numbers of opaque rectangles that the elements of a frame of the first output report, before
/// and after the limit that the backends apply.
///
/// Renders the frame twice and checks that a damage tracker given the limited elements finds
/// nothing changed the second time.
fn opaque_rects_in_frame(f: &mut Fixture) -> (usize, usize) {
    let output = f.niri_output(1);
    let State { backend, niri, .. } = f.niri_state();
    niri.update_render_elements(Some(&output));
    let scale = Scale::from(output.current_scale().fractional_scale());
    backend
        .with_primary_renderer(|renderer| {
            let mut damage_tracker = OutputDamageTracker::from_output(&output);
            let mut render = || {
                let ctx = RenderCtx {
                    renderer: &mut *renderer,
                    target: RenderTarget::Output,
                    xray: None,
                };
                let elements = niri.render_to_vec(ctx, &output, false);
                let limited = limit_opaque_regions(&elements, scale);
                let counts = (
                    opaque_rects(&elements, scale),
                    opaque_rects(&limited, scale),
                );
                let (damage, _) = damage_tracker.damage_output(1, &limited).unwrap();
                (counts, damage.is_some())
            };

            let (counts, damaged) = render();
            assert!(damaged);
            let (counts_again, damaged) = render();
            assert!(!damaged, "nothing changed between the two frames");
            assert_eq!(counts, counts_again);
            counts
        })
        .unwrap()
}

#[test]
fn egl_opaque_regions_are_limited_per_frame() {
    let mut config = Config::default();
    config.hotkey_overlay.skip_at_startup = true;
    let mut f = Fixture::with_config(config);
    f.niri_state().backend.headless().add_renderer().unwrap();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(1500, 1000);
    window.ack_last_and_commit();
    f.double_roundtrip(id);
    // Otherwise the tile is drawn through the opening animation's offscreen buffer, which reports
    // no opaque regions.
    f.niri_complete_animations();

    // Before any subsurface: 3 elements with one rectangle each.
    let (base, limited) = opaque_rects_in_frame(&mut f);
    assert_eq!((base, limited), (3, 3));

    // Under the limit, every element keeps its opaque regions.
    add_striped_subsurfaces(&mut f, id, &surface, 1, 2);
    assert_eq!(opaque_rects_in_frame(&mut f), (base + 8, base + 8));

    // Over it, the frame has no more than the limit. Subsurfaces added later are on top, so the
    // last of the new ones keeps its 18 rectangles, and the other 297 don't fit after it. The one
    // with 8 pieces behind those and the 3 elements with one rectangle still do.
    add_striped_subsurfaces(&mut f, id, &surface, 298, 3);
    let (all, limited) = opaque_rects_in_frame(&mut f);
    assert_eq!(all, base + 8 + 298 * 18);
    assert_eq!(limited, 18 + 8 + base);
    assert!(limited <= MAX_OPAQUE_RECTS_PER_RENDER);
}

#[test]
fn popup_subsurface_at_i32_min_in_window_cast_area() {
    // smithay saturates the bounding box with popups to x = i32::MIN, width i32::MAX, which ends
    // at x = -1, before the window geometry. Cropping it around the window overflowed (#288).
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(100, 100);
    window.xdg_surface.set_window_geometry(0, 0, 100, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let xdg_surface = f.client(id).window(&surface).xdg_surface.clone();
    let (popup, _, _) = f
        .client(id)
        .state
        .create_popup_at(&xdg_surface, (0, 0), (10, 10));
    f.roundtrip(id);
    f.client(id).state.attach_pixel_buffer(&popup);
    popup.commit();
    f.double_roundtrip(id);

    let (_, subsurface) = f.client(id).state.create_subsurface(&popup);
    subsurface.set_position(i32::MIN, 0);
    popup.commit();
    f.double_roundtrip(id);

    let output = f.niri_output(1);
    let (_, mapped) = f.niri().layout.windows().next().unwrap();
    assert_eq!(
        mapped.window.bbox_with_popups(),
        Rectangle::new((i32::MIN, 0).into(), (i32::MAX, 100).into())
    );
    assert_eq!(
        mapped.window.geometry(),
        Rectangle::new((0, 0).into(), (100, 100).into())
    );

    // The window keeps its 100 px, and the rest of the output's 1920 px is taken before it.
    let bbox = mapped.cast_bbox(Scale::from(1.), output_size(&output), &mut None);
    assert_eq!(bbox, Rectangle::new((-1820, 0).into(), (1920, 100).into()));
}

#[test]
fn held_window_cast_area_with_a_popup_subsurface_at_i32_min() {
    // The held bounding box keeps a popup subsurface at x = i32::MIN after it moves back, and a
    // larger limit then crops it around the window. That overflowed before #288 was fixed.
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);
    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(1920, 100);
    window.xdg_surface.set_window_geometry(0, 0, 1920, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    let xdg_surface = f.client(id).window(&surface).xdg_surface.clone();
    let (popup, _, _) = f
        .client(id)
        .state
        .create_popup_at(&xdg_surface, (0, 0), (10, 10));
    f.roundtrip(id);
    f.client(id).state.attach_pixel_buffer(&popup);
    popup.commit();
    f.double_roundtrip(id);

    let (_, subsurface) = f.client(id).state.create_subsurface(&popup);
    subsurface.set_position(i32::MIN, 0);
    popup.commit();
    f.double_roundtrip(id);

    let mut held = None;
    let mut cast_bbox = |f: &mut Fixture, max_size: (f64, f64)| {
        let (_, mapped) = f.niri().layout.windows().next().unwrap();
        mapped.cast_bbox(Scale::from(1.), max_size.into(), &mut held)
    };
    let rect = |x, w| Rectangle::new((x, 0).into(), (w, 100).into());

    // The window geometry is as wide as the limit, so the crop keeps just the window.
    assert_eq!(cast_bbox(&mut f, (1920., 1080.)), rect(0, 1920));

    // The subsurface moves back, so the window shows only itself now, but the held bounding box
    // still starts at i32::MIN. With a larger limit, as on a larger output, the held room is
    // taken before the window.
    subsurface.set_position(0, 0);
    popup.commit();
    f.double_roundtrip(id);
    let (_, mapped) = f.niri().layout.windows().next().unwrap();
    let logical: Rectangle<i32, Logical> = Rectangle::from_size((1920, 100).into());
    assert_eq!(mapped.window.bbox_with_popups(), logical);
    assert_eq!(cast_bbox(&mut f, (2560., 1440.)), rect(-640, 2560));
}

#[test]
fn destroying_many_surfaces_takes_linear_time() {
    use std::time::Duration;

    use smithay::reexports::rustix::time::{clock_gettime, ClockId};

    // The client and niri both run on this thread, so its CPU time is what their work costs; time
    // when the thread isn't running doesn't count.
    fn cpu_time() -> Duration {
        let ts = clock_gettime(ClockId::ThreadCPUTime);
        Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }

    const COUNT: usize = 20_000;
    // Roundtrip after each batch, so that the socket buffers don't fill up.
    const BATCH: usize = 1000;

    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let start = cpu_time();
    let mut surfaces = Vec::with_capacity(COUNT);
    for _ in 0..COUNT / BATCH {
        for _ in 0..BATCH {
            surfaces.push(f.client(id).state.create_surface());
        }
        f.roundtrip(id);
    }
    let create = cpu_time() - start;

    let start = cpu_time();
    for batch in surfaces.chunks(BATCH) {
        for surface in batch {
            surface.destroy();
        }
        f.roundtrip(id);
    }
    let destroy = cpu_time() - start;

    // smithay kept every surface in a Vec and scanned it to remove each destroyed one, so
    // destroying the surfaces took time quadratic in their number: in a debug build, more than 100
    // times as long as creating them. With a set, it takes about as long as creating them.
    assert!(
        destroy < create * 10,
        "destroying {COUNT} surfaces took {destroy:?}, creating them took {create:?}"
    );
}
