use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::randr::{ConnectionExt as _, MonitorInfo};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, EventMask,
    GrabMode, GrabStatus, PropMode, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

struct Terminal(Child);

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until<T>(label: &str, mut read: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(value) = read() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out: {label}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn launch(display: &str, report: &Path, dpi: Option<&str>) -> (Terminal, Window) {
    let binary =
        std::env::var_os("RTTY_TEST_BINARY").unwrap_or_else(|| env!("CARGO_BIN_EXE_rtty").into());
    let mut command = Command::new(binary);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("RTTY_") {
            command.env_remove(key);
        }
    }
    if let Some(dpi) = dpi {
        command.env("RTTY_FONT_DPI", dpi);
    }
    let terminal = Terminal(
        command
            .env("DISPLAY", display)
            .env("GDK_SCALE", "1")
            .args([
                "--config-file",
                "/dev/null",
                "--hold",
                "-e",
                "/bin/sh",
                "-c",
                "printf '%s\\n' \"$WINDOWID\" > \"$1\"",
                "sh",
            ])
            .arg(report)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let window = until("terminal startup", || {
        std::fs::read_to_string(report).ok()?.trim().parse().ok()
    });
    (terminal, window)
}

fn size(connection: &RustConnection, window: Window) -> (u16, u16) {
    let geometry = connection.get_geometry(window).unwrap().reply().unwrap();
    (geometry.width, geometry.height)
}

struct HeldButton<'a> {
    display: &'a str,
    connection: &'a RustConnection,
    pressed: bool,
}

impl HeldButton<'_> {
    fn mouse(&self, action: &str) -> bool {
        Command::new("xdotool")
            .env("DISPLAY", self.display)
            .args([action, "1"])
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn press(&mut self) {
        assert!(self.mouse("mousedown"), "xdotool mousedown failed");
        self.pressed = true;
    }

    fn release(&mut self) {
        assert!(self.mouse("mouseup"), "xdotool mouseup failed");
        self.pressed = false;
    }
}

impl Drop for HeldButton<'_> {
    fn drop(&mut self) {
        if self.pressed {
            let _ = self.mouse("mouseup");
        }
        let _ = self.connection.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = self.connection.flush();
    }
}

#[test]
#[ignore = "requires xdotool and a disposable 3840x1000 Xvfb display in RTTY_TEST_DISPLAY"]
fn terminal_resizes_when_crossing_monitors() {
    let display = std::env::var("RTTY_TEST_DISPLAY").unwrap();
    let (connection, index) = x11rb::connect(Some(&display)).unwrap();
    let screen = &connection.setup().roots[index];
    assert_eq!(
        (screen.width_in_pixels, screen.height_in_pixels),
        (3840, 1000)
    );
    let root = screen.root;
    let atom = |name| {
        connection
            .intern_atom(false, name)
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let output = connection
        .randr_get_screen_resources_current(root)
        .unwrap()
        .reply()
        .unwrap()
        .outputs[0];
    let dpi = atom(b"DPI");
    let set_dpi = |value: i32| {
        connection
            .randr_change_output_property(
                output,
                dpi,
                AtomEnum::INTEGER.into(),
                32,
                PropMode::REPLACE,
                1,
                &value.to_ne_bytes(),
            )
            .unwrap()
            .check()
            .unwrap();
    };
    set_dpi(96);
    let standard_seam = 1280;
    let dpi_seam = 2560;
    for (name, x, outputs) in [
        (&b"TEST_HIDPI"[..], dpi_seam, vec![output]),
        (b"TEST_STANDARD_LEFT", 0, vec![]),
        (b"TEST_STANDARD_RIGHT", standard_seam, vec![]),
    ] {
        connection
            .randr_set_monitor(
                root,
                MonitorInfo {
                    name: atom(name),
                    primary: false,
                    automatic: false,
                    x,
                    y: 0,
                    width: 1280,
                    height: 1000,
                    width_in_millimeters: 320,
                    height_in_millimeters: 250,
                    outputs,
                },
            )
            .unwrap()
            .check()
            .unwrap();
    }
    assert_eq!(
        connection
            .randr_get_monitors(root, true)
            .unwrap()
            .reply()
            .unwrap()
            .monitors
            .len(),
        3
    );

    let path = std::env::temp_dir().join(format!("rtty-dpi-{}", std::process::id()));
    let (_fixed, fixed) = launch(&display, &path.with_extension("high"), Some("144"));
    let (_auto, window) = launch(&display, &path.with_extension("auto"), None);
    for ext in ["high", "auto"] {
        std::fs::remove_file(path.with_extension(ext)).unwrap();
    }
    let high = size(&connection, fixed);
    let low = size(&connection, window);
    assert!(
        high.0 > low.0 && high.1 > low.1,
        "low {low:?}, high {high:?}"
    );

    let move_window = |x| {
        connection
            .configure_window(window, &ConfigureWindowAux::new().x(x))
            .unwrap()
            .check()
            .unwrap();
    };
    let normal_hints = atom(b"WM_NORMAL_HINTS");
    let hints = |window| {
        connection
            .get_property(false, window, normal_hints, AtomEnum::ANY, 0, 18)
            .unwrap()
            .reply()
            .unwrap()
            .value
    };
    let low_hints = hints(window);
    let high_hints = hints(fixed);
    assert_ne!(low_hints, high_hints);
    let stays_at = |expected_size, expected_hints: &[u8]| {
        let stop = Instant::now() + Duration::from_millis(300);
        loop {
            assert_eq!(hints(window), expected_hints, "unexpected DPI change");
            assert_eq!(
                size(&connection, window),
                expected_size,
                "unexpected window resize"
            );
            if Instant::now() >= stop {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let frame_extents = atom(b"_NET_FRAME_EXTENTS");
    connection
        .change_property32(
            PropMode::REPLACE,
            window,
            frame_extents,
            AtomEnum::CARDINAL,
            &[5, 7, 0, 0],
        )
        .unwrap()
        .check()
        .unwrap();
    set_dpi(144);
    let right_boundary = i32::from(dpi_seam) + 5;
    let left_boundary = |width| i32::from(dpi_seam) - i32::from(width) - 7;
    move_window(right_boundary - 1);
    stays_at(low, &low_hints);
    move_window(right_boundary);
    until(
        "grow when the frame is wholly on the high-DPI monitor",
        || (size(&connection, window) == high).then_some(()),
    );
    move_window(left_boundary(high.0) + 1);
    stays_at(high, &high_hints);
    move_window(left_boundary(high.0));
    until(
        "shrink when the frame is wholly on the standard-DPI monitor",
        || (size(&connection, window) == low).then_some(()),
    );

    // Like a WM driving a drag, the fixture owns the pointer grab. rtty does
    // not receive the button release, even though it can query button state.
    let grab = connection
        .grab_pointer(
            false,
            root,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(grab.status, GrabStatus::SUCCESS);
    let mut button = HeldButton {
        display: &display,
        connection: &connection,
        pressed: false,
    };
    let redirect = |mask| {
        connection
            .change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(mask))
            .unwrap()
            .check()
            .unwrap();
    };
    let request = |label: &str, expected| {
        let requested = until(label, || {
            while let Some(event) = connection.poll_for_event().unwrap() {
                if let Event::ConfigureRequest(event) = event
                    && event.window == window
                {
                    return Some((event.width, event.height));
                }
            }
            None
        });
        assert_eq!(requested, expected, "{label}");
    };
    let grant = |(width, height): (u16, u16)| {
        connection
            .configure_window(
                window,
                &ConfigureWindowAux::new()
                    .width(u32::from(width))
                    .height(u32::from(height)),
            )
            .unwrap()
            .check()
            .unwrap();
    };
    redirect(EventMask::SUBSTRUCTURE_REDIRECT);

    let same_dpi_drop = i32::from(standard_seam) - i32::from(low.0 / 2);
    // The first growth extends off the output. That resize alone must not cancel the scale change.
    let far_boundary = 3840 - i32::from(low.0) - 7;
    for (destination, before, before_hints, after, after_hints, grant_preview) in [
        (far_boundary, low, &low_hints, high, &high_hints, true),
        (
            left_boundary(high.0),
            high,
            &high_hints,
            low,
            &low_hints,
            true,
        ),
        (far_boundary + 80, low, &low_hints, high, &high_hints, true),
        (-80, high, &high_hints, low, &low_hints, true),
        (right_boundary, low, &low_hints, high, &high_hints, false),
        (same_dpi_drop, high, &high_hints, low, &low_hints, false),
    ] {
        button.press();
        move_window(destination);
        request(
            &format!("resize request while the mouse is held at x={destination}"),
            after,
        );
        if grant_preview {
            grant(after);
        }
        stays_at(if grant_preview { after } else { before }, before_hints);
        button.release();
        request("resize request after mouse release", after);
        grant(after);
        until("resize the text and window after mouse release", || {
            (size(&connection, window) == after && hints(window) == *after_hints).then_some(())
        });
    }
    redirect(EventMask::NO_EVENT);

    // Cancel an accepted preview by dropping on the original monitor or across different DPIs.
    for destination in [left_boundary(low.0), right_boundary - 1] {
        button.press();
        move_window(right_boundary);
        until("preview an accepted resize", || {
            (size(&connection, window) == high).then_some(())
        });
        stays_at(high, &low_hints);
        move_window(destination);
        button.release();
        until(
            "restore the original window size after a cancelled switch",
            || (size(&connection, window) == low).then_some(()),
        );
        stays_at(low, &low_hints);
    }

    // The font still follows the monitor after release if the WM owns the size.
    let wm_state = atom(b"_NET_WM_STATE");
    let maximized = atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
    connection
        .change_property32(
            PropMode::REPLACE,
            window,
            wm_state,
            AtomEnum::ATOM,
            &[maximized],
        )
        .unwrap()
        .check()
        .unwrap();
    button.press();
    move_window(right_boundary);
    stays_at(low, &low_hints);
    button.release();
    until("change only font metrics in a WM-sized window", || {
        (hints(window) == high_hints).then_some(())
    });
    stays_at(low, &high_hints);
    move_window(left_boundary(low.0));
    until("restore font metrics on the original monitor", || {
        (hints(window) == low_hints).then_some(())
    });
    stays_at(low, &low_hints);
    connection
        .delete_property(window, wm_state)
        .unwrap()
        .check()
        .unwrap();
    drop(button);

    move_window(right_boundary);
    until("grow again", || {
        (size(&connection, window) == high).then_some(())
    });
    set_dpi(96);
    until("follow a DPI property change without a move", || {
        (size(&connection, window) == low).then_some(())
    });
    assert_eq!(
        size(&connection, fixed),
        high,
        "FONT_DPI override must not follow RandR"
    );

    set_dpi(80);
    stays_at(low, &low_hints);
    let low_path = std::env::temp_dir().join(format!("rtty-dpi-low-{}", std::process::id()));
    let (_fresh, fresh) = launch(&display, &low_path.with_extension("fresh"), None);
    std::fs::remove_file(low_path.with_extension("fresh")).unwrap();
    until("a new terminal also ignores a DPI hint below 96", || {
        (size(&connection, fresh) == low && hints(fresh) == low_hints).then_some(())
    });
}
