//! Display scale detection from X11 properties. No Wayland dependency.
//!
//! Prefer the RandR output DPI hint. Fall back to XSettings and X resources
//! on servers that do not advertise it, including XWayland.

use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, Atom, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

/// DPI used when no scale information is available.
pub const BASE_DPI: f32 = 96.0;

/// Automatic detection never scales below 1x: other clients can publish hints
/// smaller than the configured size, such as a lock screen applying its own
/// resolution-derived DPI, and those must not shrink every terminal.
const MIN_DETECTED_DPI: f32 = BASE_DPI;
/// Upper bound for a detected DPI hint.
const MAX_DETECTED_DPI: f32 = 384.0;

fn detected_dpi(dpi: f32) -> f32 {
    dpi.clamp(MIN_DETECTED_DPI, MAX_DETECTED_DPI)
}

/// A name/value pair from an XSettings blob.
#[derive(Debug, PartialEq)]
struct Setting {
    name: Vec<u8>,
    int_value: i32,
}

/// Parses an XSettings `_XSETTINGS_SETTINGS` blob into integer settings.
/// Non-integer settings are skipped. Byte order is taken from the header.
fn parse_xsettings(data: &[u8]) -> Vec<Setting> {
    if data.len() < 12 {
        return Vec::new();
    }
    let little = match data[0] {
        0 => true,
        1 => false,
        _ => return Vec::new(),
    };
    let count = read_u32(&data[8..12], little) as usize;
    let mut out = Vec::new();
    let mut at = 12usize;
    for _ in 0..count {
        if at + 8 > data.len() {
            break;
        }
        let kind = data[at];
        let name_len = read_u16(&data[at + 2..at + 4], little) as usize;
        at += 4;
        if at + name_len > data.len() {
            break;
        }
        let name = data[at..at + name_len].to_vec();
        at += name_len;
        at = align4(at);
        let value_start = at;
        // Integer: 4 bytes. String: 4-byte length followed by bytes.
        // Color: 4 bytes. Each value block is padded to a 4-byte boundary.
        let value_len = match kind {
            0 | 2 => 4,
            1 => {
                if at + 4 > data.len() {
                    break;
                }
                let len = read_u32(&data[at..at + 4], little) as usize;
                at += 4 + len;
                at = align4(at);
                at - value_start
            }
            _ => 4,
        };
        if value_start + 4 > data.len() {
            break;
        }
        if kind == 0 {
            out.push(Setting {
                name,
                int_value: read_u32(&data[value_start..value_start + 4], little) as i32,
            });
        }
        at = align4(value_start + value_len);
    }
    out
}

/// Extracts `Xft.dpi` from an X resources (RESOURCE_MANAGER) blob.
fn parse_xresources(data: &[u8]) -> Option<f32> {
    let text = std::str::from_utf8(data).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("Xft.dpi:") {
            if let Ok(dpi) = value.trim().parse::<f32>() {
                if dpi > 0.0 {
                    return Some(dpi);
                }
            }
        }
    }
    None
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}

fn read_u16(data: &[u8], little: bool) -> u16 {
    let bytes = [data[0], data[1]];
    if little {
        u16::from_le_bytes(bytes)
    } else {
        u16::from_be_bytes(bytes)
    }
}

fn read_u32(data: &[u8], little: bool) -> u32 {
    let bytes = [data[0], data[1], data[2], data[3]];
    if little {
        u32::from_le_bytes(bytes)
    } else {
        u32::from_be_bytes(bytes)
    }
}

fn output_dpi(connection: &RustConnection, output: randr::Output, atom: Atom) -> Option<f32> {
    let integer = u32::from(xproto::AtomEnum::INTEGER);
    let reply = connection
        .randr_get_output_property(output, atom, integer, 0, 1, false, false)
        .ok()?
        .reply()
        .ok()?;
    if reply.type_ != integer
        || reply.format != 32
        || reply.num_items != 1
        || reply.bytes_after != 0
    {
        return None;
    }
    // x11rb uses native byte order for protocol data, not the server's image order.
    let dpi = i32::from_ne_bytes(reply.data.as_slice().try_into().ok()?);
    (dpi > 0).then(|| detected_dpi(dpi as f32))
}

#[derive(Clone, Copy)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    fn right(self) -> i32 {
        self.x + self.width
    }

    fn bottom(self) -> i32 {
        self.y + self.height
    }

    fn overlaps(self, other: Self) -> bool {
        self.x.max(other.x) < self.right().min(other.right())
            && self.y.max(other.y) < self.bottom().min(other.bottom())
    }
}

struct Monitor {
    bounds: Rect,
    dpi: Option<f32>,
}

pub struct MonitorDpi {
    monitors: Vec<Monitor>,
    fallback: f32,
    atom: Atom,
}

impl MonitorDpi {
    pub fn read(connection: &RustConnection, root: Window) -> Self {
        let atom = connection
            .intern_atom(true, b"DPI")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map_or(x11rb::NONE, |reply| reply.atom);
        let monitors: Vec<_> = if atom == x11rb::NONE {
            Vec::new()
        } else {
            connection
                .randr_get_monitors(root, true)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .into_iter()
                .flat_map(|reply| reply.monitors)
                .map(|monitor| Monitor {
                    bounds: Rect {
                        x: i32::from(monitor.x),
                        y: i32::from(monitor.y),
                        width: i32::from(monitor.width),
                        height: i32::from(monitor.height),
                    },
                    dpi: monitor
                        .outputs
                        .into_iter()
                        .find_map(|output| output_dpi(connection, output, atom)),
                })
                .collect()
        };
        let fallback = if monitors.is_empty() && atom != x11rb::NONE {
            legacy_output_dpi(connection, root, atom)
                .unwrap_or_else(|| desktop_dpi(connection, root))
        } else if monitors.is_empty() || monitors.iter().any(|monitor| monitor.dpi.is_none()) {
            desktop_dpi(connection, root)
        } else {
            BASE_DPI
        };
        Self {
            monitors,
            fallback,
            atom,
        }
    }

    pub fn affects_layout(&self, event: randr::NotifyEvent) -> bool {
        match event.sub_code {
            randr::Notify::CRTC_CHANGE
            | randr::Notify::OUTPUT_CHANGE
            | randr::Notify::RESOURCE_CHANGE => true,
            randr::Notify::OUTPUT_PROPERTY => {
                self.atom == x11rb::NONE || self.atom == event.u.as_op().atom
            }
            _ => false,
        }
    }

    pub fn uniform_dpi(&self) -> Option<f32> {
        let dpi = self
            .monitors
            .first()
            .and_then(|monitor| monitor.dpi)
            .unwrap_or(self.fallback);
        self.monitors
            .iter()
            .all(|monitor| monitor.dpi.unwrap_or(self.fallback) == dpi)
            .then_some(dpi)
    }

    pub fn startup_dpi(&self) -> f32 {
        self.monitors
            .iter()
            .find_map(|monitor| monitor.dpi)
            .unwrap_or(self.fallback)
    }

    pub fn for_window(&self, window: Rect) -> Option<f32> {
        // Only visible parts count. Off-screen pixels and gaps have no DPI.
        let mut visible_dpis = self
            .monitors
            .iter()
            .filter(|monitor| monitor.bounds.overlaps(window))
            .map(|monitor| monitor.dpi.unwrap_or(self.fallback));
        let dpi = visible_dpis.next()?;
        visible_dpis.all(|other| other == dpi).then_some(dpi)
    }
}

// Servers older than RandR 1.5 can expose DPI without monitor rectangles.
fn legacy_output_dpi(connection: &RustConnection, root: Window, atom: Atom) -> Option<f32> {
    let resources = connection
        .randr_get_screen_resources_current(root)
        .ok()?
        .reply()
        .ok()?;
    resources.outputs.into_iter().find_map(|output| {
        let info = connection
            .randr_get_output_info(output, resources.config_timestamp)
            .ok()?
            .reply()
            .ok()?;
        if info.connection != randr::Connection::CONNECTED {
            return None;
        }
        output_dpi(connection, output, atom)
    })
}

fn property(connection: &RustConnection, window: Window, atom: Atom) -> Option<Vec<u8>> {
    let reply = connection
        .get_property(false, window, atom, xproto::AtomEnum::ANY, 0, u32::MAX)
        .ok()?
        .reply()
        .ok()?;
    if reply.value.is_empty() {
        None
    } else {
        Some(reply.value)
    }
}

/// If no output supplies a DPI, use XSettings `Xft/DPI`, X resources
/// `Xft.dpi`, or the base DPI, multiplied by XSettings `Gdk/WindowScalingFactor`
/// or, if absent, `GDK_SCALE`.
fn desktop_dpi(connection: &RustConnection, root: Window) -> f32 {
    let settings_cookie = connection.intern_atom(false, b"_XSETTINGS_SETTINGS").ok();
    let owner_cookie = connection.intern_atom(false, b"_XSETTINGS_S0").ok();
    let settings_atom = settings_cookie.and_then(|c| c.reply().ok()).map(|r| r.atom);
    let xsettings_owner_atom = owner_cookie.and_then(|c| c.reply().ok()).map(|r| r.atom);
    let mut settings = Vec::new();
    if let (Some(owner_atom), Some(settings_atom)) = (xsettings_owner_atom, settings_atom) {
        if let Ok(reply) = connection.get_selection_owner(owner_atom) {
            if let Ok(owner_reply) = reply.reply() {
                if owner_reply.owner != Window::from(0u32) {
                    if let Some(data) = property(connection, owner_reply.owner, settings_atom) {
                        settings = parse_xsettings(&data);
                    }
                }
            }
        }
    }

    let xft_from_settings = settings
        .iter()
        .find(|s| s.name == b"Xft/DPI")
        .and_then(|s| (s.int_value > 0).then_some(s.int_value as f32 / 1024.0));
    let scale_from_settings = settings
        .iter()
        .find(|s| s.name == b"Gdk/WindowScalingFactor")
        .and_then(|s| (s.int_value > 0).then_some(s.int_value as f32));

    let resource_atom = xproto::AtomEnum::RESOURCE_MANAGER.into();
    let dpi = xft_from_settings.or_else(|| {
        property(connection, root, resource_atom).and_then(|data| parse_xresources(&data))
    });

    let env_scale = std::env::var("GDK_SCALE")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| *value > 0.0);

    let base = dpi.unwrap_or(BASE_DPI);
    let scale = scale_from_settings.or(env_scale).unwrap_or(1.0);
    detected_dpi(base * scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::connection::Connection as _;

    #[test]
    fn crossing_requires_the_visible_window_to_have_one_dpi() {
        let layout = MonitorDpi {
            monitors: [(0, 144.0), (1000, 96.0)]
                .map(|(x, dpi)| Monitor {
                    bounds: Rect {
                        x,
                        y: 0,
                        width: 1000,
                        height: 900,
                    },
                    dpi: Some(dpi),
                })
                .into(),
            fallback: 96.0,
            atom: x11rb::NONE,
        };
        let dpi = |x, y, width, height| {
            layout.for_window(Rect {
                x,
                y,
                width,
                height,
            })
        };
        assert_eq!(dpi(1000, 0, 600, 300), Some(96.0));
        assert_eq!(dpi(999, 0, 600, 300), None);
        assert_eq!(dpi(401, 0, 600, 300), None);
        assert_eq!(dpi(400, 0, 600, 300), Some(144.0));
        assert_eq!(dpi(400, 0, 900, 450), None); // Growth leaves the current DPI in place.
        assert_eq!(dpi(-300, 100, 600, 300), Some(144.0));
        assert_eq!(dpi(1700, 100, 600, 300), Some(96.0));
        assert_eq!(dpi(400, 601, 600, 300), Some(144.0));
        assert_eq!(dpi(400, -1, 600, 300), Some(144.0));
        assert_eq!(dpi(-600, 100, 600, 300), None);
        assert_eq!(dpi(0, 900, 600, 300), None);
        assert_eq!(dpi(999, -1, 600, 300), None);
        assert_eq!(dpi(0, 0, 1001, 900), None);
    }

    #[test]
    fn same_dpi_monitors_agree_even_with_a_gap() {
        let layout = MonitorDpi {
            monitors: [
                (0, 0, 900, Some(144.0)),
                (1000, 0, 900, Some(96.0)),
                (2000, 100, 800, None),
                (1000, 900, 900, Some(96.0)),
                (2000, 900, 900, Some(96.0)),
            ]
            .map(|(x, y, height, dpi)| Monitor {
                bounds: Rect {
                    x,
                    y,
                    width: 1000,
                    height,
                },
                dpi,
            })
            .into(),
            fallback: 96.0,
            atom: x11rb::NONE,
        };
        let dpi = |x, y, width, height| {
            layout.for_window(Rect {
                x,
                y,
                width,
                height,
            })
        };
        assert_eq!(dpi(1900, 100, 400, 800), Some(96.0));
        assert_eq!(dpi(1100, 800, 400, 200), Some(96.0));
        assert_eq!(dpi(1900, 800, 400, 200), Some(96.0));
        assert_eq!(dpi(1900, 99, 400, 800), Some(96.0));
        assert_eq!(dpi(2000, 0, 400, 100), None);
        assert_eq!(dpi(999, 100, 1300, 800), None);
    }

    /// Verify the actual RandR request against a disposable Xvfb display.
    #[test]
    #[ignore = "requires RTTY_TEST_DISPLAY pointing to a disposable X server"]
    fn reads_randr_output_dpi() {
        let display = std::env::var("RTTY_TEST_DISPLAY").expect("set by the Xvfb test command");
        let (connection, screen) = x11rb::connect(Some(&display)).unwrap();
        let root = connection.setup().roots[screen].root;
        let resources = connection
            .randr_get_screen_resources_current(root)
            .unwrap()
            .reply()
            .unwrap();
        let output = resources.outputs[0];
        let dpi = connection
            .intern_atom(false, b"DPI")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let integer = xproto::AtomEnum::INTEGER.into();
        let set_dpi = |type_, format, count, data: &[u8]| {
            connection
                .randr_change_output_property(
                    output,
                    dpi,
                    type_,
                    format,
                    xproto::PropMode::REPLACE,
                    count,
                    data,
                )
                .unwrap()
                .check()
                .unwrap();
        };

        set_dpi(integer, 32, 1, &144_i32.to_ne_bytes());
        assert_eq!(output_dpi(&connection, output, dpi), Some(144.0));
        assert_eq!(MonitorDpi::read(&connection, root).startup_dpi(), 144.0);

        for low in [48_i32, 80] {
            set_dpi(integer, 32, 1, &low.to_ne_bytes());
            assert_eq!(output_dpi(&connection, output, dpi), Some(96.0));
            assert_eq!(MonitorDpi::read(&connection, root).startup_dpi(), 96.0);
        }

        set_dpi(
            integer,
            32,
            2,
            &[144_i32, 192].map(i32::to_ne_bytes).concat(),
        );
        assert_eq!(output_dpi(&connection, output, dpi), None);
        set_dpi(
            xproto::AtomEnum::CARDINAL.into(),
            32,
            1,
            &144_u32.to_ne_bytes(),
        );
        assert_eq!(output_dpi(&connection, output, dpi), None);
        set_dpi(integer, 16, 1, &144_i16.to_ne_bytes());
        assert_eq!(output_dpi(&connection, output, dpi), None);
        for invalid in [0_i32, -144] {
            set_dpi(integer, 32, 1, &invalid.to_ne_bytes());
            assert_eq!(output_dpi(&connection, output, dpi), None);
        }
        connection
            .randr_delete_output_property(output, dpi)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(output_dpi(&connection, output, dpi), None);
    }

    #[test]
    fn automatic_dpi_never_shrinks_below_base() {
        assert_eq!(detected_dpi(48.0), 96.0);
        assert_eq!(detected_dpi(80.0), 96.0);
        assert_eq!(detected_dpi(96.0), 96.0);
        assert_eq!(detected_dpi(144.0), 144.0);
        assert_eq!(detected_dpi(500.0), 384.0);
    }

    #[test]
    fn parses_xft_dpi_resource() {
        let data = b"*foreground: white\nXft.dpi: 192\nXcursor.size: 24\n";
        assert_eq!(parse_xresources(data), Some(192.0));
    }

    #[test]
    fn ignores_other_resources() {
        let data = b"Xcursor.size: 24\n";
        assert_eq!(parse_xresources(data), None);
    }

    #[test]
    fn parses_little_endian_xsettings() {
        // header: little endian, serial, 2 settings
        let mut data = vec![0u8, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0];
        // setting 1: int, name "Xft/DPI", value 98304 (96 * 1024)
        data.extend_from_slice(&[0, 0, 7, 0]);
        data.extend_from_slice(b"Xft/DPI");
        data.extend_from_slice(&[0]); // name padding to 4
        data.extend_from_slice(&98304u32.to_le_bytes());
        // setting 2: int, name "Gdk/WindowScalingFactor", value 2
        let name = b"Gdk/WindowScalingFactor";
        data.extend_from_slice(&[0, 0, name.len() as u8, 0]);
        data.extend_from_slice(name);
        while data.len() % 4 != 0 {
            data.push(0);
        }
        data.extend_from_slice(&2u32.to_le_bytes());

        let settings = parse_xsettings(&data);
        assert_eq!(settings.len(), 2);
        assert_eq!(settings[0].name, b"Xft/DPI");
        assert_eq!(settings[0].int_value, 98304);
        assert_eq!(settings[1].name, name);
        assert_eq!(settings[1].int_value, 2);
    }
}
