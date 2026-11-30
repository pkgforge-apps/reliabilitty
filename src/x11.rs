//! Direct X11 protocol, using x11rb. No libX11 or XCB.

use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Instant;

use x11rb::atom_manager;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::properties::WmSizeHints;
use x11rb::protocol::Event;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::sync;
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, KeyButMask, PropMode,
    SelectionNotifyEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use xkeysym::{KeyCode, Keysym};

use crate::config::{Dimensions, Padding, WindowConfig};
use crate::input::Mods;
use crate::render::Canvas;
use crate::scale;
use crate::scrollbar;
use crate::theme::Rgb;

#[derive(Clone, Debug)]
pub enum UiEvent {
    Key {
        keysym: u32,
        mods: Mods,
        time: u32,
    },
    Button {
        button: u8,
        pressed: bool,
        x: i16,
        y: i16,
        time: u32,
        mods: Mods,
        state: u16,
    },
    Motion {
        x: i16,
        y: i16,
        mods: Mods,
        state: u16,
    },
    Resize {
        width: u16,
        height: u16,
    },
    MonitorDpi(Option<f32>),
    Expose,
    Focus(bool),
    Close,
    Paste(String),
    /// A protocol error that does not stop the loop.
    Error(String),
}

atom_manager! {
    Atoms: AtomsCookie {
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        _NET_WM_SYNC_REQUEST,
        _NET_WM_SYNC_REQUEST_COUNTER,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_WINDOW_OPACITY,
        _NET_WM_STATE,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_FRAME_EXTENTS,
        _MOTIF_WM_HINTS,
        UTF8_STRING,
        CLIPBOARD,
        PRIMARY,
        TARGETS,
        TEXT,
        PLAIN_UTF8: b"text/plain;charset=utf-8",
        INCR,
        RELIABILITTY_SELECTION,
    }
}

#[derive(Clone, Copy, Debug)]
struct PixelFormat {
    red: u32,
    green: u32,
    blue: u32,
    standard: bool,
}

impl PixelFormat {
    fn from_masks(red: u32, green: u32, blue: u32) -> Option<Self> {
        if red == 0 || green == 0 || blue == 0 {
            return None;
        }
        Some(Self {
            red: red.trailing_zeros(),
            green: green.trailing_zeros(),
            blue: blue.trailing_zeros(),
            standard: red == 0x00ff_0000 && green == 0x0000_ff00 && blue == 0x0000_00ff,
        })
    }

    fn pixel(self, color: u32) -> u32 {
        (((color >> 16) & 0xff) << self.red)
            | (((color >> 8) & 0xff) << self.green)
            | ((color & 0xff) << self.blue)
    }
}

struct ShmSegment {
    id: shm::Seg,
    address: *mut u8,
    length: usize,
    /// Pixels per row. Stays fixed while the window is resized so the
    /// compositor never sees the shared texture change layout underneath it.
    stride: usize,
}

impl ShmSegment {
    fn new(connection: &RustConnection, length: usize, stride: usize) -> Option<Self> {
        let id = connection.generate_id().ok()?;
        let reply = connection
            .shm_create_segment(id, length as u32, false)
            .ok()?
            .reply()
            .ok()?;
        let fd: OwnedFd = reply.shm_fd;
        // SAFETY: the descriptor is valid and fresh.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            let _ = connection.shm_detach(id);
            return None;
        }
        Some(Self {
            id,
            address: address as *mut u8,
            length,
            stride,
        })
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the mapping is valid for `length` bytes and not aliased.
        unsafe { std::slice::from_raw_parts_mut(self.address, self.length) }
    }

    fn unmap(&mut self) {
        if !self.address.is_null() {
            // SAFETY: the address and length came from mmap.
            unsafe {
                libc::munmap(self.address as *mut libc::c_void, self.length);
            }
            self.address = std::ptr::null_mut();
        }
    }

    fn destroy(&mut self, connection: &RustConnection) {
        self.unmap();
        let _ = connection.shm_detach(self.id);
    }
}

impl Drop for ShmSegment {
    fn drop(&mut self) {
        self.unmap();
    }
}

struct Keymap {
    min_keycode: u8,
    keysyms_per_keycode: u8,
    keysyms: Vec<u32>,
    /// Modifier bit for NumLock, which selects the digit level of keypad keys.
    numlock_mask: u16,
}

impl Keymap {
    fn new(connection: &RustConnection) -> Result<Self, String> {
        let setup = connection.setup();
        let min_keycode = setup.min_keycode;
        let max_keycode = setup.max_keycode;
        let count = max_keycode.saturating_sub(min_keycode).saturating_add(1);
        let reply = connection
            .get_keyboard_mapping(min_keycode, count)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        let mut keymap = Self {
            min_keycode,
            keysyms_per_keycode: reply.keysyms_per_keycode,
            keysyms: reply.keysyms,
            numlock_mask: 1 << 4,
        };
        keymap.numlock_mask = keymap.find_numlock_mask(connection);
        Ok(keymap)
    }

    fn find_numlock_mask(&self, connection: &RustConnection) -> u16 {
        let Ok(cookie) = connection.get_modifier_mapping() else {
            return self.numlock_mask;
        };
        let Ok(reply) = cookie.reply() else {
            return self.numlock_mask;
        };
        let per = reply.keycodes.len() / 8;
        if per == 0 {
            return self.numlock_mask;
        }
        for (index, codes) in reply.keycodes.chunks(per).enumerate() {
            if codes.iter().any(|code| {
                *code >= self.min_keycode && self.keysym_at(*code, 0) == xkeysym::key::Num_Lock
            }) {
                return 1 << index;
            }
        }
        self.numlock_mask
    }

    fn keysym_at(&self, keycode: u8, column: u8) -> u32 {
        if keycode < self.min_keycode || column >= self.keysyms_per_keycode {
            return 0;
        }
        let index = (keycode as usize - self.min_keycode as usize)
            * self.keysyms_per_keycode as usize
            + column as usize;
        self.keysyms.get(index).copied().unwrap_or(0)
    }

    fn keysym(&self, keycode: u8, group: u8, shift: bool, alt_gr: bool) -> u32 {
        if self.keysyms_per_keycode == 0 {
            return 0;
        }
        let mut column = group.saturating_mul(2) + u8::from(shift);
        if alt_gr && group == 0 && self.keysyms_per_keycode >= 4 {
            column = 2 + u8::from(shift);
        }
        if column >= self.keysyms_per_keycode {
            column = u8::from(shift);
        }
        xkeysym::keysym(
            KeyCode::new(keycode as u32),
            column,
            KeyCode::new(self.min_keycode as u32),
            self.keysyms_per_keycode,
            &self.keysyms,
        )
        .map(|keysym| keysym.raw())
        .unwrap_or(0)
    }
}

#[derive(Default)]
struct Clipboard {
    clipboard_text: Option<String>,
    primary_text: Option<String>,
    pending: Option<PendingPaste>,
}

struct PendingPaste {
    selection: u8,
    fallback: bool,
}

pub struct X11 {
    connection: RustConnection,
    root: Window,
    window: Window,
    gc: xproto::Gcontext,
    atoms: Atoms,
    pixel_format: PixelFormat,
    depth: u8,
    colormap: Option<xproto::Colormap>,
    argb: bool,
    background_alpha: u8,
    width: u16,
    height: u16,
    monitor_dpi: Option<scale::MonitorDpi>,
    reported_dpi: Option<f32>,
    frame_extents: [i32; 4],
    dpi_drag_size: Option<(u16, u16)>,
    keymap: Keymap,
    xkb: bool,
    shm: Option<ShmSegment>,
    shm_failed: bool,
    shm_fresh: bool,
    /// Basic and extended frame counters advertised through
    /// `_NET_WM_SYNC_REQUEST_COUNTER`. Current mutter only watches the
    /// extended one; the basic one keeps older window managers working.
    sync_counters: Option<(sync::Counter, sync::Counter)>,
    /// Serial of the last `_NET_WM_SYNC_REQUEST` still awaiting a drawn frame.
    sync_serial: Option<sync::Int64>,
    /// Whether the pending request asked for the extended protocol
    /// (`data.l[4]` nonzero), which wants an odd value before the even one.
    sync_extended: bool,
    /// Arrival time of the pending sync request; stale ones are dropped.
    sync_pending_at: Option<Instant>,
    /// Arrival time of the last sync request, for interval learning.
    sync_last_at: Option<Instant>,
    /// Smoothed interval between consecutive sync requests, if observed.
    sync_interval: Option<std::time::Duration>,
    clipboard: Clipboard,
    last_time: u32,
    fullscreen: bool,
}

pub fn connect() -> Result<(RustConnection, usize), String> {
    x11rb::connect(None).map_err(|error| format!("cannot open X11 display: {error}"))
}

impl X11 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        connection: RustConnection,
        screen_number: usize,
        window_config: &WindowConfig,
        title: &str,
        instance: &str,
        class: &str,
        dimensions: Dimensions,
        cell_width: u16,
        cell_height: u16,
        background: Rgb,
    ) -> Result<Self, String> {
        let screen = connection.setup().roots[screen_number].clone();
        let root = screen.root;
        let root_visual = screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|visual| visual.visual_id == screen.root_visual)
            .cloned()
            .ok_or_else(|| "the root visual is not described by the server".to_string())?;
        let argb_visual = screen
            .allowed_depths
            .iter()
            .find(|depth| depth.depth == 32)
            .and_then(|depth| {
                depth
                    .visuals
                    .iter()
                    .find(|visual| {
                        visual.class == xproto::VisualClass::TRUE_COLOR
                            || visual.class == xproto::VisualClass::DIRECT_COLOR
                    })
                    .cloned()
            });
        let (depth, visual_id, visual, argb) = match argb_visual {
            Some(visual) => (32, visual.visual_id, visual, true),
            None => (screen.root_depth, screen.root_visual, root_visual, false),
        };
        if visual.class != xproto::VisualClass::TRUE_COLOR
            && visual.class != xproto::VisualClass::DIRECT_COLOR
        {
            return Err("Reliabilitty needs a TrueColor X11 visual".to_string());
        }
        let pixel_format =
            PixelFormat::from_masks(visual.red_mask, visual.green_mask, visual.blue_mask)
                .ok_or_else(|| "the X11 visual has no RGB masks".to_string())?;
        let background_alpha = (window_config.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        let atoms = Atoms::new(&connection)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        let window = connection
            .generate_id()
            .map_err(|error| error.to_string())?;
        let gc = connection
            .generate_id()
            .map_err(|error| error.to_string())?;
        let colormap = if argb {
            let colormap = connection
                .generate_id()
                .map_err(|error| error.to_string())?;
            connection
                .create_colormap(xproto::ColormapAlloc::NONE, colormap, root, visual_id)
                .map_err(|error| error.to_string())?;
            Some(colormap)
        } else {
            None
        };

        let padding = window_config.padding;
        let gutter = scrollbar::width(cell_width);
        let (width, height) = dimensions.window_pixels(padding, cell_width, cell_height, gutter);
        let mut background_pixel = pixel_format.pixel(crate::render::rgb(background));
        if argb {
            background_pixel |= (background_alpha as u32) << 24;
        }
        let event_mask = EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::FOCUS_CHANGE
            | EventMask::PROPERTY_CHANGE
            | EventMask::VISIBILITY_CHANGE
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW;
        let mut attributes = xproto::CreateWindowAux::new()
            .bit_gravity(xproto::Gravity::NORTH_WEST)
            .background_pixel(background_pixel)
            .border_pixel(0)
            .event_mask(event_mask);
        if let Some(colormap) = colormap {
            attributes.colormap = Some(colormap);
        }
        connection
            .create_window(
                depth,
                window,
                root,
                0,
                0,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                visual_id,
                &attributes,
            )
            .map_err(|error| error.to_string())?;
        connection
            .create_gc(gc, window, &xproto::CreateGCAux::new())
            .map_err(|error| error.to_string())?;

        let sync_counters = if connection
            .extension_information(sync::X11_EXTENSION_NAME)
            .ok()
            .flatten()
            .is_some()
        {
            let basic = connection
                .generate_id()
                .map_err(|error| error.to_string())?;
            let extended = connection
                .generate_id()
                .map_err(|error| error.to_string())?;
            let zero = sync::Int64 { hi: 0, lo: 0 };
            sync::create_counter(&connection, basic, zero).map_err(|error| error.to_string())?;
            sync::create_counter(&connection, extended, zero).map_err(|error| error.to_string())?;
            connection
                .change_property32(
                    PropMode::REPLACE,
                    window,
                    atoms._NET_WM_SYNC_REQUEST_COUNTER,
                    AtomEnum::CARDINAL,
                    &[basic, extended],
                )
                .map_err(|error| error.to_string())?;
            Some((basic, extended))
        } else {
            None
        };

        set_title_properties(&connection, window, &atoms, title)?;
        let mut class_name = Vec::new();
        class_name.extend_from_slice(instance.as_bytes());
        class_name.push(0);
        class_name.extend_from_slice(class.as_bytes());
        class_name.push(0);
        connection
            .change_property8(
                PropMode::REPLACE,
                window,
                xproto::AtomEnum::WM_CLASS,
                xproto::AtomEnum::STRING,
                &class_name,
            )
            .map_err(|error| error.to_string())?;
        let pid = std::process::id();
        connection
            .change_property32(
                PropMode::REPLACE,
                window,
                atoms._NET_WM_PID,
                xproto::AtomEnum::CARDINAL,
                &[pid],
            )
            .map_err(|error| error.to_string())?;
        let mut protocols = vec![atoms.WM_DELETE_WINDOW];
        if sync_counters.is_some() {
            protocols.push(atoms._NET_WM_SYNC_REQUEST);
        }
        connection
            .change_property32(
                PropMode::REPLACE,
                window,
                atoms.WM_PROTOCOLS,
                xproto::AtomEnum::ATOM,
                &protocols,
            )
            .map_err(|error| error.to_string())?;
        if !argb && window_config.opacity < 1.0 {
            set_opacity_property(&connection, window, &atoms, window_config.opacity)?;
        }
        if window_config.decorations.eq_ignore_ascii_case("none") {
            connection
                .change_property32(
                    PropMode::REPLACE,
                    window,
                    atoms._MOTIF_WM_HINTS,
                    atoms._MOTIF_WM_HINTS,
                    &[2, 0, 0, 0, 0],
                )
                .map_err(|error| error.to_string())?;
        }
        match window_config.startup_mode.to_ascii_lowercase().as_str() {
            "maximized" => {
                connection
                    .change_property32(
                        PropMode::REPLACE,
                        window,
                        atoms._NET_WM_STATE,
                        xproto::AtomEnum::ATOM,
                        &[
                            atoms._NET_WM_STATE_MAXIMIZED_VERT,
                            atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                        ],
                    )
                    .map_err(|error| error.to_string())?;
            }
            "fullscreen" => {
                connection
                    .change_property32(
                        PropMode::REPLACE,
                        window,
                        atoms._NET_WM_STATE,
                        xproto::AtomEnum::ATOM,
                        &[atoms._NET_WM_STATE_FULLSCREEN],
                    )
                    .map_err(|error| error.to_string())?;
            }
            _ => {}
        }

        let hints = size_hints(padding, cell_width, cell_height, gutter);
        hints
            .set_normal_hints(&connection, window)
            .map_err(|error| error.to_string())?;
        connection
            .map_window(window)
            .map_err(|error| error.to_string())?;
        connection.flush().map_err(|error| error.to_string())?;

        let keymap = Keymap::new(&connection)?;
        let xkb = connection
            .extension_information(xkb::X11_EXTENSION_NAME)
            .ok()
            .flatten()
            .is_some()
            && connection
                .xkb_use_extension(1, 0)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some();

        let shm = if connection
            .extension_information(shm::X11_EXTENSION_NAME)
            .ok()
            .flatten()
            .is_some()
        {
            connection
                .shm_query_version()
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some()
        } else {
            false
        };

        Ok(Self {
            connection,
            root,
            window,
            gc,
            atoms,
            pixel_format,
            depth,
            colormap,
            argb,
            background_alpha,
            width,
            height,
            monitor_dpi: None,
            reported_dpi: None,
            frame_extents: [0; 4],
            dpi_drag_size: None,
            keymap,
            xkb,
            shm: None,
            shm_failed: !shm,
            shm_fresh: false,
            sync_counters,
            sync_serial: None,
            sync_extended: false,
            sync_pending_at: None,
            sync_last_at: None,
            sync_interval: None,
            clipboard: Clipboard::default(),
            last_time: 0,
            fullscreen: window_config
                .startup_mode
                .eq_ignore_ascii_case("fullscreen"),
        })
    }

    pub fn configure_dpi(&mut self, configured: f32) -> f32 {
        if configured > 0.0 {
            if self.monitor_dpi.take().is_some() {
                let _ = self
                    .connection
                    .randr_select_input(self.root, randr::NotifyMask::default())
                    .ok()
                    .and_then(|cookie| cookie.check().ok());
            }
            self.reported_dpi = None;
            return configured;
        }
        if self.monitor_dpi.is_none() {
            let mask = randr::NotifyMask::SCREEN_CHANGE
                | randr::NotifyMask::CRTC_CHANGE
                | randr::NotifyMask::OUTPUT_CHANGE
                | randr::NotifyMask::OUTPUT_PROPERTY
                | randr::NotifyMask::RESOURCE_CHANGE;
            let _ = self
                .connection
                .randr_select_input(self.root, mask)
                .ok()
                .and_then(|cookie| cookie.check().ok());
        }
        let layout = scale::MonitorDpi::read(&self.connection, self.root);
        let startup_dpi = layout.startup_dpi();
        self.monitor_dpi = Some(layout);
        self.frame_extents = self.read_frame_extents().unwrap_or_default();
        self.reported_dpi = self.dpi_at_window();
        self.reported_dpi.unwrap_or(startup_dpi)
    }

    fn dpi_at_window(&self) -> Option<f32> {
        let layout = self.monitor_dpi.as_ref()?;
        if let Some(dpi) = layout.uniform_dpi() {
            return Some(dpi);
        }
        // ConfigureNotify coordinates may be relative to a window-manager frame.
        let point = self
            .connection
            .translate_coordinates(self.window, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        let [left, right, top, bottom] = self.frame_extents;
        // Moving the frame can change the target. Our own preview resize cannot.
        let (width, height) = self.dpi_drag_size.unwrap_or((self.width, self.height));
        layout.for_window(scale::Rect {
            x: i32::from(point.dst_x) - left,
            y: i32::from(point.dst_y) - top,
            width: i32::from(width) + left + right,
            height: i32::from(height) + top + bottom,
        })
    }

    pub fn set_dpi_drag_size(&mut self, size: Option<(u16, u16)>) {
        self.dpi_drag_size = size;
    }

    fn read_frame_extents(&self) -> Option<[i32; 4]> {
        let reply = self
            .connection
            .get_property(
                false,
                self.window,
                self.atoms._NET_FRAME_EXTENTS,
                AtomEnum::CARDINAL,
                0,
                4,
            )
            .ok()?
            .reply()
            .ok()?;
        if reply.value_len != 4 || reply.bytes_after != 0 {
            return None;
        }
        let mut values = reply.value32()?;
        let mut extents = [0; 4];
        for extent in &mut extents {
            *extent = i32::from(u16::try_from(values.next()?).ok()?);
        }
        Some(extents)
    }

    pub fn fd(&self) -> std::os::fd::RawFd {
        self.connection.stream().as_raw_fd()
    }

    pub fn window_id(&self) -> u32 {
        self.window
    }

    pub fn is_argb(&self) -> bool {
        self.argb
    }

    pub fn background_alpha(&self) -> u8 {
        self.background_alpha
    }

    pub fn set_opacity(&mut self, opacity: f32) -> Result<(), String> {
        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        self.background_alpha = alpha;
        if self.argb {
            return Ok(());
        }
        if opacity < 1.0 {
            set_opacity_property(&self.connection, self.window, &self.atoms, opacity)?;
        } else {
            self.connection
                .delete_property(self.window, self.atoms._NET_WM_WINDOW_OPACITY)
                .map_err(|error| error.to_string())?;
        }
        self.connection.flush().map_err(|error| error.to_string())
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    /// Duration of one display frame, from the active RandR mode's dot clock.
    /// Falls back to 16 ms when RandR is unavailable or reports no usable mode.
    pub fn frame_interval(&self) -> std::time::Duration {
        const FALLBACK: std::time::Duration = std::time::Duration::from_millis(16);
        let resources = match self
            .connection
            .randr_get_screen_resources_current(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        {
            Some(reply) => reply,
            None => return FALLBACK,
        };
        let crtc_cookies: Vec<_> = resources
            .crtcs
            .iter()
            .filter_map(|crtc| {
                self.connection
                    .randr_get_crtc_info(*crtc, resources.config_timestamp)
                    .ok()
            })
            .collect();
        let origin_cookie = self
            .connection
            .translate_coordinates(self.window, self.root, 0, 0)
            .ok();
        let mut active: Vec<_> = crtc_cookies
            .into_iter()
            .filter_map(|cookie| cookie.reply().ok())
            .filter(|info| info.width > 0 && info.height > 0)
            .collect();
        let origin = origin_cookie.and_then(|cookie| cookie.reply().ok());
        if let Some(origin) = origin {
            let x = origin.dst_x as i32 + self.width as i32 / 2;
            let y = origin.dst_y as i32 + self.height as i32 / 2;
            active.sort_by_key(|info| {
                let inside = x >= info.x as i32
                    && x < info.x as i32 + info.width as i32
                    && y >= info.y as i32
                    && y < info.y as i32 + info.height as i32;
                std::cmp::Reverse(inside)
            });
        }
        for info in active {
            if let Some(mode) = resources.modes.iter().find(|mode| mode.id == info.mode) {
                let total = mode.htotal as u64 * mode.vtotal as u64;
                if total > 0 && mode.dot_clock > 0 {
                    let micros = total * 1_000_000 / mode.dot_clock as u64;
                    let interval = std::time::Duration::from_micros(micros);
                    if interval >= std::time::Duration::from_millis(1)
                        && interval <= std::time::Duration::from_millis(100)
                    {
                        return interval;
                    }
                }
            }
        }
        FALLBACK
    }

    pub fn time(&self) -> u32 {
        self.last_time
    }

    pub fn set_title(&self, title: &str) -> Result<(), String> {
        set_title_properties(&self.connection, self.window, &self.atoms, title)?;
        self.connection.flush().map_err(|error| error.to_string())
    }

    pub fn set_size_hints(
        &self,
        padding: Padding,
        cell_width: u16,
        cell_height: u16,
        gutter: u16,
    ) -> Result<(), String> {
        size_hints(padding, cell_width, cell_height, gutter)
            .set_normal_hints(&self.connection, self.window)
            .map_err(|error| error.to_string())?;
        self.connection.flush().map_err(|error| error.to_string())
    }

    pub fn grab_pointer(&self) {
        let mask = EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let _ = self.connection.grab_pointer(
            false,
            self.window,
            mask,
            xproto::GrabMode::ASYNC,
            xproto::GrabMode::ASYNC,
            0u32,
            0u32,
            0u32,
        );
        let _ = self.connection.flush();
    }

    pub fn ungrab_pointer(&self) {
        let _ = self.connection.ungrab_pointer(0u32);
        let _ = self.connection.flush();
    }

    pub fn toggle_fullscreen(&mut self) -> Result<(), String> {
        let action = if self.fullscreen { 0 } else { 1 };
        self.fullscreen = !self.fullscreen;
        let event = ClientMessageEvent {
            response_type: xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: self.window,
            type_: self.atoms._NET_WM_STATE,
            data: [action, self.atoms._NET_WM_STATE_FULLSCREEN, 0, 1, 0].into(),
        };
        self.connection
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            )
            .map_err(|error| error.to_string())?;
        self.connection.flush().map_err(|error| error.to_string())
    }

    pub fn bell(&self) {
        let _ = self.connection.bell(0);
        let _ = self.connection.flush();
    }

    pub fn resize_window(&self, width: u16, height: u16) -> Result<(), String> {
        self.connection
            .configure_window(
                self.window,
                &xproto::ConfigureWindowAux::new()
                    .width(width as u32)
                    .height(height as u32),
            )
            .map_err(|error| error.to_string())?;
        self.connection.flush().map_err(|error| error.to_string())
    }

    pub fn pointer_buttons_down(&self) -> Option<bool> {
        let pointer = self
            .connection
            .query_pointer(self.root)
            .ok()?
            .reply()
            .ok()?;
        let buttons = KeyButMask::BUTTON1
            | KeyButMask::BUTTON2
            | KeyButMask::BUTTON3
            | KeyButMask::BUTTON4
            | KeyButMask::BUTTON5;
        Some(u16::from(pointer.mask) & u16::from(buttons) != 0)
    }

    pub fn wm_controls_size(&self) -> bool {
        if self.fullscreen {
            return true;
        }
        let Some(state) = self
            .connection
            .get_property(
                false,
                self.window,
                self.atoms._NET_WM_STATE,
                AtomEnum::ATOM,
                0,
                u32::MAX,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        else {
            return false;
        };
        state.value32().is_some_and(|mut atoms| {
            atoms.any(|atom| {
                atom == self.atoms._NET_WM_STATE_FULLSCREEN
                    || atom == self.atoms._NET_WM_STATE_MAXIMIZED_VERT
                    || atom == self.atoms._NET_WM_STATE_MAXIMIZED_HORZ
            })
        })
    }

    /// Presents damaged rows of the canvas. Damage is measured in terminal
    /// rows; `cell_height` and `origin_y` translate it into pixel rows.
    pub fn present(
        &mut self,
        canvas: &Canvas,
        damage: &crate::vt::Damage,
        cell_height: u16,
        origin_y: i32,
    ) {
        let (first, height) = if damage.all {
            (0u16, canvas.height)
        } else {
            let Some((first, last)) = damage.range() else {
                return;
            };
            let top = origin_y + first as i32 * cell_height as i32;
            let bottom = origin_y + (last as i32 + 1) * cell_height as i32;
            let top = top.clamp(0, canvas.height as i32) as u16;
            let bottom = bottom.clamp(0, canvas.height as i32) as u16;
            (top, bottom.saturating_sub(top))
        };
        if height == 0 || canvas.width == 0 {
            return;
        }
        self.put_image(canvas, 0, first, canvas.width, height);
    }

    fn clip_rect(
        canvas: &Canvas,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> (usize, usize, usize, usize) {
        let cw = canvas.width as usize;
        let x0 = (x as usize).min(cw);
        let y0 = (y as usize).min(canvas.height as usize);
        let w = (x0 + width as usize).min(cw) - x0;
        let h = (y0 + height as usize).min(canvas.height as usize) - y0;
        (x0, y0, w, h)
    }

    fn put_image(&mut self, canvas: &Canvas, x: u16, y: u16, width: u16, height: u16) {
        let (x0, y0, w, h) = Self::clip_rect(canvas, x, y, width, height);
        if w == 0 || h == 0 {
            return;
        }
        if self.write_rect(canvas, x0, y0, w, h).is_some() && self.shm_copy(canvas, x0, y0, w, h) {
            return;
        }
        self.present_slow(canvas, y0 as u16, h as u16);
    }

    /// Copies the requested rectangle from the canvas into the shared segment,
    /// translating from the canvas stride to the segment stride. Returns
    /// `Some(true)` when a freshly allocated segment caused a full-canvas copy.
    fn write_rect(
        &mut self,
        canvas: &Canvas,
        x0: usize,
        y0: usize,
        w: usize,
        h: usize,
    ) -> Option<bool> {
        self.ensure_shm(canvas.stride, canvas.height);
        if self.shm_failed {
            return None;
        }
        let fresh = self.shm_fresh;
        self.shm_fresh = false;
        let segment = self.shm.as_mut()?;
        // A freshly allocated segment has undefined contents, so populate the
        // whole texture once instead of just the requested rectangle.
        let (x0, y0, w, h) = if fresh {
            (
                0usize,
                0usize,
                canvas.width as usize,
                canvas.height as usize,
            )
        } else {
            (x0, y0, w, h)
        };
        let stride = segment.stride;
        let row_bytes = stride * 4;
        let buffer_stride = canvas.stride as usize;
        if stride < canvas.width as usize || (y0 + h) * row_bytes > segment.length {
            return None;
        }
        if x0 == 0 && w == buffer_stride && buffer_stride == stride {
            let source = y0 * buffer_stride;
            let count = h * buffer_stride;
            if source + count > canvas.pixels.len() {
                return None;
            }
            let destination = y0 * row_bytes;
            Self::write_pixels(
                self.pixel_format,
                &canvas.pixels[source..source + count],
                &mut segment.bytes()[destination..destination + count * 4],
            );
            return Some(fresh);
        }
        for row in 0..h {
            let source = (y0 + row) * buffer_stride + x0;
            let destination = (y0 + row) * row_bytes + x0 * 4;
            if source + w > canvas.pixels.len() {
                return None;
            }
            Self::write_pixels(
                self.pixel_format,
                &canvas.pixels[source..source + w],
                &mut segment.bytes()[destination..destination + w * 4],
            );
        }
        Some(fresh)
    }

    fn shm_copy(&self, canvas: &Canvas, x0: usize, y0: usize, w: usize, h: usize) -> bool {
        let Some(segment) = &self.shm else {
            return false;
        };
        let ok = self
            .connection
            .shm_put_image(
                self.window,
                self.gc,
                segment.stride as u16,
                canvas.height,
                x0 as u16,
                y0 as u16,
                w as u16,
                h as u16,
                x0 as i16,
                y0 as i16,
                self.depth,
                xproto::ImageFormat::Z_PIXMAP.into(),
                false,
                segment.id,
                0,
            )
            .is_ok();
        if ok {
            let _ = self.connection.flush();
        }
        ok
    }

    /// Presents only the changed edge strips into the shared segment, then
    /// re-uploads the whole window from it. A resize discards the window's X
    /// pixmap, but the segment keeps every already drawn pixel because its row
    /// stride is fixed, so no full CPU-side copy is needed.
    pub fn present_rects(&mut self, canvas: &Canvas, rects: &[(u16, u16, u16, u16)]) {
        let mut ok = true;
        for &(x, y, width, height) in rects {
            let (x0, y0, w, h) = Self::clip_rect(canvas, x, y, width, height);
            if w > 0 && h > 0 {
                match self.write_rect(canvas, x0, y0, w, h) {
                    Some(true) => break,
                    Some(false) => {}
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
        }
        // A resize discards the window's X pixmap even on a composited
        // desktop, so re-upload the whole window from the shared segment.
        if ok && self.shm_copy(canvas, 0, 0, canvas.width as usize, canvas.height as usize) {
            return;
        }
        self.present_slow(canvas, 0, canvas.height);
    }

    fn write_pixels(format: PixelFormat, source: &[u32], destination: &mut [u8]) {
        if format.standard {
            // SAFETY: both slices have the same byte length.
            let pixels = unsafe {
                std::slice::from_raw_parts_mut(destination.as_mut_ptr() as *mut u32, source.len())
            };
            pixels.copy_from_slice(source);
        } else {
            for (index, pixel) in source.iter().enumerate() {
                let alpha = *pixel & 0xff00_0000;
                let pixel = format.pixel(*pixel) | alpha;
                destination[index * 4..index * 4 + 4].copy_from_slice(&pixel.to_ne_bytes());
            }
        }
    }

    fn present_slow(&mut self, canvas: &Canvas, first: u16, height: u16) {
        let width = canvas.width as usize;
        let stride = canvas.stride as usize;
        let mut bytes = vec![0; width * height as usize * 4];
        for row in 0..height as usize {
            let source = (first as usize + row) * stride;
            let destination = row * width * 4;
            Self::write_pixels(
                self.pixel_format,
                &canvas.pixels[source..source + width],
                &mut bytes[destination..destination + width * 4],
            );
        }
        let result = self.connection.put_image(
            xproto::ImageFormat::Z_PIXMAP,
            self.window,
            self.gc,
            canvas.width,
            height,
            0,
            first as i16,
            0,
            self.depth,
            &bytes,
        );
        if result.is_ok() {
            let _ = self.connection.flush();
        }
    }

    fn ensure_shm(&mut self, width: u16, height: u16) {
        let width = width as usize;
        let height = height as usize;
        if let Some(segment) = &self.shm
            && segment.stride >= width
            && segment.length >= segment.stride.saturating_mul(height).saturating_mul(4)
        {
            return;
        }
        self.destroy_shm();
        if self.shm_failed {
            return;
        }
        // XWayland uses this segment as the window texture. Keeping the row
        // stride fixed for a whole drag stops the compositor reinterpreting
        // already drawn pixels. A wider total_width costs more per frame than
        // the occasional recreation when the canvas stride grows.
        let stride = width.max(1);
        let rows = height
            .saturating_add(height / 2)
            .max(height.saturating_add(128));
        let capacity = stride.saturating_mul(rows).saturating_mul(4).max(1 << 20);
        match ShmSegment::new(&self.connection, capacity, stride) {
            Some(segment) => {
                self.shm = Some(segment);
                self.shm_fresh = true;
            }
            None => self.shm_failed = true,
        }
    }

    /// Releases an oversized shared segment after the canvas stride compacts,
    /// so subsequent frames match stride and use a single contiguous copy.
    pub fn reset_shm(&mut self) {
        self.destroy_shm();
    }

    fn destroy_shm(&mut self) {
        if let Some(mut segment) = self.shm.take() {
            segment.destroy(&self.connection);
        }
    }

    pub fn set_size(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
    }

    /// Whether the window manager is waiting for the current frame to be
    /// acknowledged through the `_NET_WM_SYNC_REQUEST` counter.
    pub fn sync_pending(&mut self) -> bool {
        if let Some(at) = self.sync_pending_at
            && Instant::now().duration_since(at) > std::time::Duration::from_millis(500)
        {
            self.sync_serial = None;
            self.sync_pending_at = None;
            return false;
        }
        self.sync_serial.is_some()
    }

    /// Frame cadence learned from the window manager's sync requests. Expires
    /// shortly after requests stop so the display-derived interval is restored.
    pub fn sync_frame_interval(&mut self) -> Option<std::time::Duration> {
        if let Some(last) = self.sync_last_at
            && Instant::now().duration_since(last) > std::time::Duration::from_millis(500)
        {
            self.sync_interval = None;
            self.sync_last_at = None;
        }
        self.sync_interval
    }

    /// Acknowledges all repainting requested by the last
    /// `_NET_WM_SYNC_REQUEST`, unblocking the next configure event.
    pub fn acknowledge_sync(&mut self) {
        let Some(serial) = self.sync_serial.take() else {
            return;
        };
        self.sync_pending_at = None;
        let Some((basic, extended)) = self.sync_counters else {
            return;
        };
        let mut sent = true;
        if self.sync_extended {
            // Extended protocol: an odd value marks the frame as started and
            // the next even value marks it as drawn. An even value reached by
            // adding exactly one to an odd one is a frame the client drew as
            // soon as it could, which the window manager presents without
            // waiting for its sync delay. Jumping straight to the requested
            // value is read as a paced frame and held back.
            let (begin, end) = extended_sync_values(serial);
            for value in [begin, end] {
                sent &= sync::set_counter(&self.connection, extended, value).is_ok();
            }
        } else {
            for counter in [extended, basic] {
                sent &= sync::set_counter(&self.connection, counter, serial).is_ok();
            }
        }
        if sent {
            let _ = self.connection.flush();
        }
    }

    pub fn poll(&mut self) -> Result<Vec<UiEvent>, String> {
        let mut events = Vec::new();
        let mut resize_at: Option<usize> = None;
        let mut refresh_dpi = false;
        let mut refresh_frame = false;
        let mut moved = false;
        let original = (self.width, self.height);
        loop {
            let event = self
                .connection
                .poll_for_event()
                .map_err(|error| error.to_string())?;
            let Some(event) = event else {
                break;
            };
            if let Some(layout) = &self.monitor_dpi {
                match &event {
                    Event::RandrScreenChangeNotify(_) => refresh_dpi = true,
                    Event::RandrNotify(notice) if layout.affects_layout(*notice) => {
                        refresh_dpi = true
                    }
                    Event::MapNotify(notice) if notice.window == self.window => moved = true,
                    Event::ReparentNotify(notice) if notice.window == self.window => moved = true,
                    Event::PropertyNotify(notice)
                        if notice.window == self.window
                            && notice.atom == self.atoms._NET_FRAME_EXTENTS =>
                    {
                        refresh_frame = true;
                    }
                    _ => {}
                }
            }
            if let Event::ConfigureNotify(configure) = &event
                && configure.window == self.window
            {
                moved = true;
                self.set_size(configure.width, configure.height);
                push_resize(
                    &mut events,
                    &mut resize_at,
                    configure.width,
                    configure.height,
                );
                continue;
            }
            self.handle_event(event, &mut events);
        }
        if let Some(index) = resize_at
            && (self.width, self.height) == original
        {
            events.remove(index);
            resize_at = None;
        }
        // A configure generates an Expose for the new edge, which the resize
        // path repaints itself. Drop only that one; other Exposes in the batch
        // (e.g. an uncovered region) still need a full redraw.
        drop_resize_expose(&mut events, resize_at);
        if refresh_dpi {
            self.monitor_dpi = Some(scale::MonitorDpi::read(&self.connection, self.root));
        }
        if refresh_frame {
            self.frame_extents = self.read_frame_extents().unwrap_or_default();
        }
        if moved || refresh_dpi || refresh_frame {
            let dpi = self.dpi_at_window();
            if self.reported_dpi != dpi {
                self.reported_dpi = dpi;
                events.push(UiEvent::MonitorDpi(dpi));
            }
        }
        Ok(events)
    }

    fn handle_event(&mut self, event: Event, output: &mut Vec<UiEvent>) {
        match event {
            Event::KeyPress(event) => {
                self.last_time = event.time;
                let mods = mods_from_mask(event.state);
                let keysym = self.key_keysym(event.detail, event.state);
                output.push(UiEvent::Key {
                    keysym,
                    mods,
                    time: event.time,
                });
            }
            Event::KeyRelease(_) => {}
            Event::ButtonPress(event) | Event::ButtonRelease(event) => {
                let pressed = event.response_type & 0x7f == xproto::BUTTON_PRESS_EVENT;
                self.last_time = event.time;
                output.push(UiEvent::Button {
                    button: event.detail,
                    pressed,
                    x: event.event_x,
                    y: event.event_y,
                    time: event.time,
                    mods: mods_from_mask(event.state),
                    state: u16::from(event.state),
                });
            }
            Event::MotionNotify(event) => {
                self.last_time = event.time;
                output.push(UiEvent::Motion {
                    x: event.event_x,
                    y: event.event_y,
                    mods: mods_from_mask(event.state),
                    state: u16::from(event.state),
                });
            }
            Event::Expose(event) => {
                if event.window == self.window && event.count == 0 {
                    output.push(UiEvent::Expose);
                }
            }
            Event::FocusIn(event) => {
                if event.event == self.window {
                    output.push(UiEvent::Focus(true));
                }
            }
            Event::FocusOut(event) => {
                if event.event == self.window {
                    output.push(UiEvent::Focus(false));
                }
            }
            Event::MappingNotify(_) => {
                if let Ok(keymap) = Keymap::new(&self.connection) {
                    self.keymap = keymap;
                }
            }
            Event::ClientMessage(event) => {
                if event.window == self.window
                    && event.type_ == self.atoms.WM_PROTOCOLS
                    && event.format == 32
                {
                    let data = event.data.as_data32();
                    if data[0] == self.atoms.WM_DELETE_WINDOW {
                        output.push(UiEvent::Close);
                    } else if data[0] == self.atoms._NET_WM_SYNC_REQUEST
                        && self.sync_counters.is_some()
                    {
                        let now = Instant::now();
                        if let Some(previous) = self.sync_last_at {
                            let delta = now.duration_since(previous);
                            if delta >= std::time::Duration::from_millis(1)
                                && delta <= std::time::Duration::from_millis(100)
                            {
                                self.sync_interval = Some(match self.sync_interval {
                                    Some(old) => (old * 3 + delta) / 4,
                                    None => delta,
                                });
                            }
                        }
                        self.sync_last_at = Some(now);
                        self.sync_serial = Some(normalize_sync_serial(sync::Int64 {
                            hi: data[3] as i32,
                            lo: data[2],
                        }));
                        self.sync_extended = data[4] != 0;
                        self.sync_pending_at = Some(now);
                    }
                }
            }
            Event::SelectionRequest(event) => {
                self.answer_selection(event);
            }
            Event::SelectionClear(event) => {
                if event.selection == self.atoms.CLIPBOARD {
                    self.clipboard.clipboard_text = None;
                } else if event.selection == self.atoms.PRIMARY {
                    self.clipboard.primary_text = None;
                }
            }
            Event::SelectionNotify(event) => {
                self.receive_selection(event, output);
            }
            Event::Error(error) => {
                output.push(UiEvent::Error(format!("X11 error: {error:?}")));
            }
            Event::PropertyNotify(_) => {}
            Event::VisibilityNotify(_) => {}
            Event::EnterNotify(_) => {}
            Event::LeaveNotify(_) => {}
            _ => {}
        }
    }

    /// Resolves a keycode to a keysym using the active XKB group from `state`.
    fn key_keysym(&self, keycode: u8, state: KeyButMask) -> u32 {
        let flags = u16::from(state);
        let shift = flags & u16::from(KeyButMask::SHIFT) != 0;
        let alt_gr = flags & u16::from(KeyButMask::MOD5) != 0;
        // XKB encodes the 2-bit active group index in bits 13..=14 of core event state.
        let group = if self.xkb && self.keymap.keysyms_per_keycode > 2 {
            ((flags >> 13) & 0x3) as u8
        } else {
            0
        };
        let mut keysym = self.keymap.keysym(keycode, group, shift, alt_gr);
        if keysym == 0 {
            keysym = self.keymap.keysym(keycode, 0, shift, false);
        }
        // XKB maps NumLock to the shifted level of keypad keys, but the core
        // mapping only indexes by Shift. Resolve the digit level explicitly.
        if flags & self.keymap.numlock_mask != 0 && Keysym::new(keysym).is_keypad_key() {
            let digits = self.keymap.keysym(keycode, group, true, alt_gr);
            if Keysym::new(digits).is_keypad_key() {
                keysym = digits;
            }
        }
        if flags & u16::from(KeyButMask::LOCK) != 0
            && let Some(ch) = Keysym::new(keysym).key_char()
            && ch.is_alphabetic()
        {
            let swapped = if ch.is_uppercase() {
                ch.to_lowercase().next()
            } else {
                ch.to_uppercase().next()
            };
            if let Some(swapped) = swapped {
                keysym = Keysym::from_char(swapped).raw();
            }
        }
        keysym
    }

    pub fn set_clipboard(
        &mut self,
        text: &str,
        primary: bool,
        clipboard: bool,
        time: u32,
    ) -> Result<(), String> {
        if primary {
            self.clipboard.primary_text = Some(text.to_string());
            self.connection
                .set_selection_owner(self.window, self.atoms.PRIMARY, time)
                .map_err(|error| error.to_string())?;
        }
        if clipboard {
            self.clipboard.clipboard_text = Some(text.to_string());
            self.connection
                .set_selection_owner(self.window, self.atoms.CLIPBOARD, time)
                .map_err(|error| error.to_string())?;
        }
        self.connection.flush().map_err(|error| error.to_string())
    }

    pub fn clipboard_text(&self, primary: bool) -> Option<&str> {
        if primary {
            self.clipboard.primary_text.as_deref()
        } else {
            self.clipboard.clipboard_text.as_deref()
        }
    }

    pub fn request_paste(&mut self, primary: bool, time: u32) -> Result<(), String> {
        let selection = if primary {
            self.atoms.PRIMARY
        } else {
            self.atoms.CLIPBOARD
        };
        self.clipboard.pending = Some(PendingPaste {
            selection: if primary { b'p' } else { b'c' },
            fallback: false,
        });
        self.connection
            .convert_selection(
                self.window,
                selection,
                self.atoms.UTF8_STRING,
                self.atoms.RELIABILITTY_SELECTION,
                time,
            )
            .map_err(|error| error.to_string())?;
        self.connection.flush().map_err(|error| error.to_string())
    }

    fn receive_selection(&mut self, event: SelectionNotifyEvent, output: &mut Vec<UiEvent>) {
        let Some(pending) = self.clipboard.pending.take() else {
            return;
        };
        if event.property == AtomEnum::NONE.into() {
            if !pending.fallback {
                let selection = if pending.selection == b'p' {
                    self.atoms.PRIMARY
                } else {
                    self.atoms.CLIPBOARD
                };
                self.clipboard.pending = Some(PendingPaste {
                    selection: pending.selection,
                    fallback: true,
                });
                let _ = self.connection.convert_selection(
                    self.window,
                    selection,
                    u32::from(xproto::AtomEnum::STRING),
                    self.atoms.RELIABILITTY_SELECTION,
                    event.time,
                );
                let _ = self.connection.flush();
            }
            return;
        }
        let reply = self.connection.get_property(
            true,
            self.window,
            event.property,
            xproto::AtomEnum::ANY,
            0,
            4 * 1024 * 1024,
        );
        let Ok(cookie) = reply else {
            return;
        };
        let Ok(reply) = cookie.reply() else {
            return;
        };
        if reply.type_ == self.atoms.INCR {
            // No INCR support; skip large transfers.
            let _ = self.connection.delete_property(self.window, event.property);
            return;
        }
        let text = String::from_utf8_lossy(&reply.value)
            .trim_end_matches('\0')
            .to_string();
        output.push(UiEvent::Paste(text));
    }

    fn answer_selection(&mut self, event: xproto::SelectionRequestEvent) {
        let text = if event.selection == self.atoms.CLIPBOARD {
            self.clipboard.clipboard_text.clone()
        } else if event.selection == self.atoms.PRIMARY {
            self.clipboard.primary_text.clone()
        } else {
            None
        };
        let Some(text) = text else {
            self.send_selection_notify(&event, 0);
            return;
        };
        let property = if event.property == 0 {
            event.target
        } else {
            event.property
        };
        let success = if event.target == self.atoms.TARGETS {
            self.connection
                .change_property32(
                    PropMode::REPLACE,
                    event.requestor,
                    property,
                    xproto::AtomEnum::ATOM,
                    &[
                        self.atoms.TARGETS,
                        self.atoms.UTF8_STRING,
                        xproto::AtomEnum::STRING.into(),
                        self.atoms.TEXT,
                        self.atoms.PLAIN_UTF8,
                    ],
                )
                .is_ok()
        } else if event.target == self.atoms.UTF8_STRING
            || event.target == self.atoms.TEXT
            || event.target == self.atoms.PLAIN_UTF8
            || event.target == u32::from(xproto::AtomEnum::STRING)
        {
            self.connection
                .change_property8(
                    PropMode::REPLACE,
                    event.requestor,
                    property,
                    event.target,
                    text.as_bytes(),
                )
                .is_ok()
        } else {
            false
        };
        if success {
            self.send_selection_notify(&event, property);
        } else {
            self.send_selection_notify(&event, 0);
        }
        let _ = self.connection.flush();
    }

    fn send_selection_notify(&self, request: &xproto::SelectionRequestEvent, property: Atom) {
        let event = SelectionNotifyEvent {
            response_type: xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property,
        };
        let _ = self
            .connection
            .send_event(false, request.requestor, EventMask::NO_EVENT, event);
    }

    pub fn shutdown(&mut self) {
        self.destroy_shm();
        if let Some((basic, extended)) = self.sync_counters.take() {
            let _ = sync::destroy_counter(&self.connection, basic);
            let _ = sync::destroy_counter(&self.connection, extended);
        }
        let _ = self.connection.free_gc(self.gc);
        let _ = self.connection.destroy_window(self.window);
        if let Some(colormap) = self.colormap.take() {
            let _ = self.connection.free_colormap(colormap);
        }
        let _ = self.connection.flush();
    }
}

impl Drop for X11 {
    fn drop(&mut self) {
        self.destroy_shm();
    }
}

fn set_title_properties(
    connection: &RustConnection,
    window: Window,
    atoms: &Atoms,
    title: &str,
) -> Result<(), String> {
    connection
        .change_property8(
            PropMode::REPLACE,
            window,
            xproto::AtomEnum::WM_NAME,
            xproto::AtomEnum::STRING,
            title.as_bytes(),
        )
        .map_err(|error| error.to_string())?;
    connection
        .change_property8(
            PropMode::REPLACE,
            window,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            title.as_bytes(),
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn set_opacity_property(
    connection: &RustConnection,
    window: Window,
    atoms: &Atoms,
    opacity: f32,
) -> Result<(), String> {
    let value = (opacity.clamp(0.0, 1.0) * u32::MAX as f32) as u32;
    connection
        .change_property32(
            PropMode::REPLACE,
            window,
            atoms._NET_WM_WINDOW_OPACITY,
            xproto::AtomEnum::CARDINAL,
            &[value],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Smallest grid the window may be resized to. Below this a shell prompt is
/// taller than the viewport and cursor-up redraws cannot stay consistent with
/// the terminal's rows.
const MIN_COLS: i32 = 20;
const MIN_ROWS: i32 = 5;

fn size_hints(padding: Padding, cell_width: u16, cell_height: u16, gutter: u16) -> WmSizeHints {
    let base_x = padding.x as i32 * 2 + gutter as i32;
    let base_y = padding.y as i32 * 2;
    // No `size_increment`: snapping the window to whole cells makes its edge
    // jump by a full cell on every configure event, even at the display
    // refresh rate. Arbitrary pixel sizes let the edge track the pointer; the
    // grid stays whole-cell and the remainder becomes background/padding.
    WmSizeHints {
        min_size: Some((
            base_x + cell_width as i32 * MIN_COLS,
            base_y + cell_height as i32 * MIN_ROWS,
        )),
        ..WmSizeHints::new()
    }
}

fn mods_from_mask(mask: KeyButMask) -> Mods {
    let flags = u16::from(mask);
    Mods {
        shift: flags & u16::from(KeyButMask::SHIFT) != 0,
        control: flags & u16::from(KeyButMask::CONTROL) != 0,
        alt: flags & u16::from(KeyButMask::MOD1) != 0,
        super_key: flags & u16::from(KeyButMask::MOD4) != 0,
    }
}

/// A zero serial already equals the counter's initial value; setting it again
/// may not generate a counter-change notify on some window managers.
fn normalize_sync_serial(mut serial: sync::Int64) -> sync::Int64 {
    if serial.hi == 0 && serial.lo == 0 {
        serial.lo = 1;
    }
    serial
}

/// Counter values for the extended protocol: odd when the frame starts, the
/// following even value when it is drawn. An odd request is rounded up to the
/// even value above it first, since only even values are valid requests.
fn extended_sync_values(request: sync::Int64) -> (sync::Int64, sync::Int64) {
    let value = ((request.hi as i64) << 32) | request.lo as i64;
    let even = value + (value & 1);
    let split = |value: i64| sync::Int64 {
        hi: (value >> 32) as i32,
        lo: value as u32,
    };
    (split(even + 1), split(even + 2))
}

/// Removes the single Expose generated by a resize, keeping any other Exposes.
fn drop_resize_expose(events: &mut Vec<UiEvent>, resize_at: Option<usize>) {
    if resize_at.is_some()
        && let Some(expose) = events
            .iter()
            .position(|event| matches!(event, UiEvent::Expose))
    {
        events.remove(expose);
    }
}

/// Replaces the resize event already queued for this batch instead of adding
/// another one, so a burst of configure events produces a single repaint.
fn push_resize(events: &mut Vec<UiEvent>, resize_at: &mut Option<usize>, width: u16, height: u16) {
    let resize = UiEvent::Resize { width, height };
    match *resize_at {
        Some(index) => events[index] = resize,
        None => {
            *resize_at = Some(events.len());
            events.push(resize);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Tests for configure-event coalescing.

    use super::*;

    #[test]
    fn resize_burst_keeps_only_the_last_size() {
        let mut events = Vec::new();
        let mut resize_at = None;
        push_resize(&mut events, &mut resize_at, 80, 24);
        events.push(UiEvent::Focus(true));
        push_resize(&mut events, &mut resize_at, 100, 30);
        push_resize(&mut events, &mut resize_at, 120, 40);
        assert_eq!(events.len(), 2);
        match events[0] {
            UiEvent::Resize { width, height } => assert_eq!((width, height), (120, 40)),
            ref other => panic!("expected a resize event, got {other:?}"),
        }
        assert!(matches!(events[1], UiEvent::Focus(true)));
    }

    #[test]
    fn zero_sync_serial_is_normalized() {
        let serial = normalize_sync_serial(sync::Int64 { hi: 0, lo: 0 });
        assert_eq!((serial.hi, serial.lo), (0, 1));
        let serial = normalize_sync_serial(sync::Int64 { hi: 1, lo: 0 });
        assert_eq!((serial.hi, serial.lo), (1, 0));
        let serial = normalize_sync_serial(sync::Int64 { hi: 0, lo: 42 });
        assert_eq!((serial.hi, serial.lo), (0, 42));
    }

    #[test]
    fn extended_sync_goes_odd_then_next_even() {
        let pair = |hi, lo| {
            let (begin, end) = extended_sync_values(sync::Int64 { hi, lo });
            (
                ((begin.hi as i64) << 32) | begin.lo as i64,
                ((end.hi as i64) << 32) | end.lo as i64,
            )
        };
        assert_eq!(pair(0, 240), (241, 242));
        assert_eq!(pair(0, 241), (243, 244));
        assert_eq!(pair(0, u32::MAX - 1), (u32::MAX as i64, 1 << 32));
        assert_eq!(pair(1, 0), ((1 << 32) + 1, (1 << 32) + 2));
    }

    #[test]
    fn resize_drops_only_one_expose() {
        let mut events = vec![
            UiEvent::Expose,
            UiEvent::Resize {
                width: 80,
                height: 24,
            },
        ];
        drop_resize_expose(&mut events, Some(1));
        assert!(events.iter().all(|e| !matches!(e, UiEvent::Expose)));
        assert!(matches!(events[0], UiEvent::Resize { .. }));

        let mut events = vec![
            UiEvent::Expose,
            UiEvent::Resize {
                width: 80,
                height: 24,
            },
            UiEvent::Expose,
        ];
        drop_resize_expose(&mut events, Some(1));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, UiEvent::Expose))
                .count(),
            1
        );

        let mut events = vec![UiEvent::Expose, UiEvent::Expose];
        drop_resize_expose(&mut events, None);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn size_hints_do_not_snap_to_cells() {
        let hints = size_hints(Padding { x: 2, y: 3 }, 10, 20, 12);
        assert_eq!(hints.base_size, None);
        assert_eq!(hints.size_increment, None);
        assert_eq!(hints.min_size, Some((216, 106)));
    }
}
