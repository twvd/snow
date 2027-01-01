use crate::capture_shortcut::{CAPTURE_SHORTCUT, CaptureShortcut, KeyUse};
use crate::dialogs::about::AboutDialog;
use crate::dialogs::confirm::ConfirmDialog;
use crate::dialogs::diskimage::{DiskImageDialog, DiskImageDialogResult, lisa_disk_limit_checkbox};
use crate::dialogs::diskoptions::DiskOptionsDialog;
use crate::dialogs::filedialog::SnowFileDialog;
use crate::dialogs::modelselect::{
    ModelSelectionDialog, ModelSelectionResult, explain_no_absolute_mouse,
};
use crate::emulator::{EmulatorInitArgs, ScsiSlot};
use crate::emulator::{EmulatorState, NOTIFIER_DISASSEMBLY, NOTIFIER_MEMORY, NOTIFIER_WATCHPOINTS};
use crate::joystick::{JoyBinding, JoyBindings, JoyInput, Joystick, assign, default_bindings};
use crate::keymap::{char_to_keystroke, map_winit_keycode};
use crate::settings::{AppSettings, CmdKeyMapping, PromptChoice};
use crate::uniform::{UNIFORM_ACTION, UniformAction};
use crate::widgets::arrangement::arrange;
use crate::widgets::breakpoints::BreakpointsWidget;
use crate::widgets::disassembly::DisassemblyWidget;
use crate::widgets::framebuffer::{FramebufferWidget, ScalingAlgorithm};
use crate::widgets::instruction_history::InstructionHistoryWidget;
use crate::widgets::memory::MemoryViewerWidget;
use crate::widgets::peripherals::PeripheralsWidget;
use crate::widgets::registers::RegistersWidget;
use crate::widgets::systrap_history::SystrapHistoryWidget;
use crate::widgets::terminal::TerminalWidget;
use crate::widgets::watchpoints::WatchpointsWidget;
use crate::workspace::{FramebufferMode, Workspace};
use snow_core::cpu_m68k::bus::InspectView;
use snow_core::devices::floppy_manager::{FloppyAccessMode, KeptFloppy, follow_links};
use snow_core::devices::{
    DeviceConfig, DeviceModel, DisplayHandle, FloppyImages, FloppyInfo, FunctionConfig,
    FunctionStatus, HardDiskConfig, bus_id,
};
use snow_core::emulator::MouseMode;
use snow_core::emulator::comm::{EmulatorSpeed, UserMessageType};
use snow_core::emulator::comm::{GuestScreen, MemoryNotifierRange};
use snow_core::emulator::save::{SaveHeader, load_state_header};
use snow_core::mac::MacModel;
use snow_core::mac::scc::SccCh;
use snow_core::mac::serial_bridge::SerialBridgeConfig;
use snow_core::tickable::Ticks;
use snow_floppy::loaders::{FloppyImageLoader, FloppyImageSaver, ImageType};
use snow_floppy::{Floppy, FloppyBitData, FloppyType, OriginalTrackType};

use anyhow::{Context, Result, anyhow, bail};
use eframe::egui;
use egui_file_dialog::{DialogMode, DirectoryEntry};
use egui_toast::{Toast, ToastKind, ToastOptions};
use rand::Rng;
use strum::IntoEnumIterator;

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use std::{env, fs};

macro_rules! persistent_window_s {
    ($gui:expr, $title:expr, $default_size:expr) => {{
        let mut w = egui::Window::new($title);
        if let Some(r) = $gui.workspace.get_window($title) {
            w = w.default_rect(r);
        } else {
            w = w.default_size($default_size);
        }
        w
    }};
}

macro_rules! persistent_window {
    ($gui:expr, $title:expr) => {{
        let mut w = egui::Window::new($title);
        if let Some(r) = $gui.workspace.get_window($title) {
            w = w.default_rect(r);
        }
        w
    }};
}

fn truncate(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        None => s,
        Some((idx, _)) => &s[..idx],
    }
}

enum FloppyDialogTarget {
    /// Load a disk into the drive named by the ids of its bus and of its slot
    Load(String, String),
    /// Save the disk with this number to a file, which becomes the file of the disk
    SaveAs(u32),
    /// Save a copy of the disk with this number to a file
    SaveCopy(u32),
}

/// In-flight question awaiting an answer from [`ConfirmDialog`]. Each
/// variant records the data needed to dispatch the chosen action when
/// the user picks a button.
#[derive(Default)]
enum PendingConfirm {
    #[default]
    None,
    /// User picked a non-MOOF floppy and a sibling `.moof` was found.
    /// Button indices: 0 = load MOOF, 1 = load original, 2 = cancel.
    MoofVariant {
        bus: String,
        slot: String,
        original: PathBuf,
        moof: PathBuf,
        wp: bool,
    },
    /// A floppy load waits for the answer to its one question:
    /// - "Enable floppy writeback?" Button indices: 0 = load with writeback, 1 = load without.
    ///   'Remember' enabled.
    /// - For an image of which the emulator keeps a disk with changes, "Insert the floppy with its
    ///   changes?" Button indices: 0 = insert the kept disk, 1 = forget it and load the image,
    ///   2 = cancel. If writeback isn't decided, the checkbox asks for it.
    LoadFloppy(LoadFloppyParams),
    /// User picked an image whose format has no writer and no MOOF sibling
    /// exists. Offer to save them as a sibling file.
    /// Button indices: 0 = save MOOF and load it, 1 = load original, 2 = cancel.
    OfferMoofConversion {
        bus: String,
        slot: String,
        original: PathBuf,
        moof_path: PathBuf,
        moof_bytes: Vec<u8>,
        wp: bool,
    },
}

/// How the caller of a floppy load asks for writeback
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WritebackRequest {
    /// As the settings say, asking the user if they say so
    Settings,
    /// As the settings say, without asking: "Ask each time" is off. For the images given on the
    /// command line.
    SettingsNoQuestion,
    /// On, as the file dialog's "Writeback" checkbox asks
    On,
}

/// A floppy load once its image file is picked: what is decided before anything is asked
struct LoadFloppyParams {
    bus: String,
    slot: String,
    path: PathBuf,
    images: FloppyImages,
    /// "Mount write-protected"
    write_protected: bool,
    /// Writeback, if it is decided. None: the user is asked.
    writeback: Option<bool>,
    kept: KeptDisk,
}

/// What becomes of the kept disk of the file of a floppy load, which has changes that aren't saved
#[derive(Clone, Copy)]
enum KeptDisk {
    /// The file has none
    None,
    /// The user is asked: insert it, or forget it and load the file
    Ask(u32),
    /// It goes in, with its changes
    Insert(u32),
    /// It is forgotten, and the file loaded
    Forget(u32),
}

/// Bytes of the disassembly listing from the PC on
const DISASSEMBLY_LENGTH: u32 = 200;

/// Counts of the Lisa's mouse per host pixel. One count per pixel moves the pointer too fast,
/// and the Office System speeds up the reports of more than about 4 counts by half again
/// (measured in Snow with LOS 3.1). A guess at a comfortable speed, not the real mouse's
/// resolution.
const LISA_MOUSE_SCALE: f32 = 0.5;

#[derive(Clone)]
struct Snowflake {
    x: f32,
    y: f32,
    velocity_x: f32,
    velocity_y: f32,
    size: f32,
    opacity: f32,
}

impl Snowflake {
    fn new(screen_width: f32) -> Self {
        let mut rng = rand::rng();
        Self {
            x: rng.random_range(0.0..screen_width),
            y: -10.0,
            velocity_x: rng.random_range(-1.0..1.0),
            velocity_y: rng.random_range(1.0..3.0),
            size: rng.random_range(2.0..6.0),
            opacity: rng.random_range(0.5..1.0),
        }
    }

    fn update(&mut self, delta_time: f32) {
        self.x += self.velocity_x * delta_time * 60.0;
        self.y += self.velocity_y * delta_time * 60.0;

        // Add some drift
        self.velocity_x += (rand::rng().random::<f32>() - 0.5) * 0.1 * delta_time;
        self.velocity_x = self.velocity_x.clamp(-2.0, 2.0);
    }

    fn is_off_screen(&self, screen_height: f32) -> bool {
        self.y > screen_height + 10.0
    }

    fn draw(&self, ui: &egui::Ui) {
        let rect = egui::Rect::from_center_size(
            egui::Pos2::new(self.x, self.y),
            egui::Vec2::splat(self.size),
        );

        ui.painter().rect_filled(
            rect,
            egui::CornerRadius::same(1),
            egui::Color32::from_white_alpha((self.opacity * 255.0) as u8),
        );
    }
}

pub struct SnowGui {
    workspace: Workspace,
    workspace_file: Option<PathBuf>,
    load_windows: bool,
    first_draw: bool,
    in_fullscreen: bool,
    /// Window is fully occluded: covered by another window, minimized, on another
    /// Space, or the display is asleep. Used to throttle rendering, since an
    /// occluded window has no compositor vsync to pace the render loop against.
    occluded: bool,
    in_zen_mode: bool,
    pre_fullscreen_mouse_mode: Option<MouseMode>,
    /// The mouse mode to restore when the Apple IIe Card leaves the front
    pre_iie_mouse_mode: Option<MouseMode>,
    /// Sub-pixel remainder of scaled relative mouse motion, carried to the next event
    mouse_rel_remainder: egui::Vec2,
    mouse_grabbed: bool,
    mouse_grab_applied: bool,
    mouse_grab_hint_shown: bool,
    capture_shortcut: CaptureShortcut,
    mouse_button_down: bool,
    /// The machine has the right mouse button down
    mouse_right_button_down: bool,
    /// The toolbar's Power key button holds the key down
    power_key_down: bool,

    wev_recv: crossbeam_channel::Receiver<egui_winit::winit::event::WindowEvent>,

    toasts: egui_toast::Toasts,
    /// The egui context, kept to make the widget of a display when a machine has several
    egui_ctx: egui::Context,
    /// The displays of the machine, at least one. The settings of the first are what the
    /// menus change, and the others are drawn with them.
    displays: Vec<FramebufferWidget>,
    registers: RegistersWidget,
    breakpoints: BreakpointsWidget,
    memory: MemoryViewerWidget,
    watchpoints: WatchpointsWidget,
    /// Cycle counter where the machine last stopped, to tell it stopped elsewhere
    last_stop_cycles: Ticks,
    instruction_history: InstructionHistoryWidget,
    systrap_history: SystrapHistoryWidget,
    terminal: [TerminalWidget; 2],
    disassembly: DisassemblyWidget,

    workspace_dialog: SnowFileDialog,
    hdd_dialog: SnowFileDialog,
    /// The bus and the slot of the hard disk the dialog is for
    hdd_dialog_target: (String, String),
    cdrom_dialog: SnowFileDialog,
    cdrom_dialog_idx: usize,
    cdrom_files_dialog: SnowFileDialog,
    cdrom_folder_dialog: SnowFileDialog,
    /// The floppy image pickers, one per kind of image: the Mac's, and one per label of the
    /// files of the other drives. Each is made the first time a drive asks for it, and kept,
    /// so that it opens in the folder it was last in.
    floppy_dialogs: HashMap<&'static str, SnowFileDialog>,
    /// The kind of image of the open picker, and whether its drive writes to its images
    floppy_dialog_images: FloppyImages,
    floppy_dialog_writable: bool,
    /// The Apple IIe Card's joystick input (None without the card)
    iie_joystick: Option<Joystick>,
    /// The Apple IIe joystick mapping window is open
    joy_mapping_open: bool,
    /// The binding being assigned in the mapping window: the next key or
    /// controller button pressed goes there
    joy_capture: Option<(JoyInput, usize)>,
    floppy_dialog_last: Option<DirectoryEntry>,
    floppy_dialog_last_image: Option<FloppyBitData>,
    floppy_dialog_last_type: Option<ImageType>,
    floppy_dialog_target: FloppyDialogTarget,
    /// The "Mount write-protected" menu option: floppy images are mounted
    /// write-protected, except from the file dialog, whose write-protect
    /// checkbox starts checked.
    floppy_wp_default: bool,
    floppy_dialog_wp: bool,
    /// The picker's writeback checkbox: the picked image is loaded with writeback on
    floppy_dialog_wb: bool,
    /// Whether the image last selected in the picker can be loaded with writeback, by its path:
    /// the picker asks at each frame, and the answer reads the file
    floppy_dialog_wb_possible: Option<(PathBuf, bool)>,
    /// The "Report at most 16 MB" option of a Lisa's empty parallel port: a new disk reports
    /// at most that. The checkbox of the dialogs that create or load its image starts as the
    /// option is.
    lisa_disk_limit_default: bool,
    lisa_disk_dialog_limit: bool,
    create_disk_dialog: DiskImageDialog,
    disk_options_dialog: DiskOptionsDialog,
    #[cfg(feature = "ethernet_nat")]
    nat_dialog: crate::dialogs::nat::NatDialog,
    /// The host's DNS server, and when it was looked up (see `host_dns()`)
    #[cfg(feature = "ethernet_nat")]
    host_dns: (Option<std::time::Instant>, Option<std::net::IpAddr>),
    record_dialog: SnowFileDialog,
    model_dialog: ModelSelectionDialog,
    model_dialog_prefill_pending: bool,
    about_dialog: AboutDialog,
    state_dialog: SnowFileDialog,
    state_dialog_last: Option<DirectoryEntry>,
    state_dialog_last_header: Option<SaveHeader>,
    state_dialog_screenshot: egui::TextureHandle,
    shared_dir_dialog: SnowFileDialog,
    #[cfg(feature = "afp_server")]
    afp_dir_dialog: SnowFileDialog,
    #[cfg(feature = "ethernet")]
    pcap_capture_dialog: SnowFileDialog,
    /// The bus and the slot of the Ethernet adapter the dialog is for
    #[cfg(feature = "ethernet")]
    pcap_capture_dialog_target: (String, String),

    error_dialog_open: bool,
    #[cfg(feature = "afp_server")]
    afp_advanced_open: bool,
    #[cfg(feature = "afp_server")]
    afp_advanced_snapshot: snow_core::mac::serial_bridge::AfpSettings,
    /// The printer port's bridge the file server replaced, put back when
    /// the server is turned off. It is not saved in the workspace.
    #[cfg(feature = "afp_server")]
    afp_replaced_bridge: Option<SerialBridgeConfig>,
    error_string: String,
    confirm_dialog: ConfirmDialog,
    pending_confirm: PendingConfirm,
    ui_active: bool,
    last_running: bool,
    last_iie_in_front: bool,

    // Snowflakes
    snowflakes: Vec<Snowflake>,
    last_snowflake_time: Instant,
    snowflake_spawn_timer: f32,

    settings: AppSettings,
    emu: EmulatorState,

    /// Whether the user has fast-forward enabled.
    ff_on: bool,
    /// Timestamp of the last user input that triggered a dynamic fast-forward slowdown.
    dynamic_ff_input_time: Option<Instant>,

    /// The RPM adjustment of each floppy drive, by the ids of its bus and of its slot
    floppy_rpm_adjustment: HashMap<(String, String), i32>,

    /// Temporary files that need cleanup on exit
    temp_files: Vec<PathBuf>,

    /// Quick state save slots
    quick_states: [Option<PathBuf>; 5],

    /// Pending serial bridge configurations from CLI args (applied after emulator starts)
    pending_serial_bridges: [Option<SerialBridgeConfig>; 2],

    /// Whether CLI serial bridges have been applied (to avoid re-applying on each frame)
    serial_bridges_applied: bool,

    /// Queue of keystrokes to type from clipboard text
    type_clipboard_queue: VecDeque<crate::keymap::KeyStroke>,
    /// Frames to wait before sending the next keystroke
    type_clipboard_delay: u8,

    /// Shared flag set when the user clicks "Do not show again" on a mode toast
    mode_toast_hide_requested: Arc<AtomicBool>,
    /// The same for the toast about the mouse of a NeXT
    next_mouse_toast_hide_requested: Arc<AtomicBool>,
}

impl SnowGui {
    const TOAST_DURATION: Duration = Duration::from_secs(3);
    const MODE_TOAST_KIND: u32 = 0;
    const NEXT_MOUSE_TOAST_KIND: u32 = 1;
    /// How long the toast about the mouse of a NeXT stays: there is more to read, and a button
    const NEXT_MOUSE_TOAST_DURATION: Duration = Duration::from_secs(10);
    /// The widest a toast's text gets before it wraps
    const TOAST_TEXT_WIDTH: f32 = 450.0;
    const ZOOM_FACTORS: [f32; 8] = [0.5, 0.8, 1.0, 1.2, 1.5, 2.0, 3.0, 4.0];
    const SUBMENU_WIDTH: f32 = 175.0;
    const DYNAMIC_FF_RESUME_MS: u64 = 500;

    /// Returns the target fast-forward speed based on current limit settings.
    fn ff_target_speed(&self) -> EmulatorSpeed {
        if self.settings.fastforward_limit_enabled {
            EmulatorSpeed::FastForward(self.settings.fastforward_limit)
        } else {
            EmulatorSpeed::Uncapped
        }
    }

    /// Toggles fast-forward on/off, updating `ff_on` and clearing dynamic FF state.
    fn toggle_ff(&mut self) {
        self.ff_on = !self.ff_on;
        self.dynamic_ff_input_time = None;
        if self.ff_on {
            self.emu.set_speed(self.ff_target_speed());
        } else {
            self.emu.set_speed(if self.emu.has_audio() {
                EmulatorSpeed::Accurate
            } else {
                EmulatorSpeed::Video
            });
        }
    }

    /// Called on any user input (key press, mouse button, mouse move).
    fn on_user_input(&mut self) {
        if self.settings.dynamic_fastforward && self.ff_on {
            // When dynamic fast-forward is active, slows the emulator to Video speed
            // and records the time so it can resume after inactivity.
            if self.dynamic_ff_input_time.is_none() {
                self.emu.set_speed(EmulatorSpeed::Video);
            }
            self.dynamic_ff_input_time = Some(Instant::now());
        }
    }

    /// Parse serial bridge mode string from CLI argument
    fn parse_serial_bridge_mode(mode: &str) -> Option<SerialBridgeConfig> {
        let mode = mode.to_lowercase();
        if mode == "pty" {
            Some(SerialBridgeConfig::Pty)
        } else if let Some(port_str) = mode.strip_prefix("tcp:") {
            port_str.parse::<u16>().ok().map(SerialBridgeConfig::Tcp)
        } else if mode == "localtalk" {
            Some(SerialBridgeConfig::LocalTalk)
        } else {
            log::warn!(
                "Invalid serial bridge mode: '{}'. Use 'pty', 'tcp:PORT' or 'localtalk'",
                mode
            );
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        wev_recv: crossbeam_channel::Receiver<egui_winit::winit::event::WindowEvent>,
        initial_file: Option<String>,
        zoom_factor: f32,
        fullscreen: bool,
        zen: bool,
        serial_bridge_a: Option<&str>,
        serial_bridge_b: Option<&str>,
        floppies: &[(String, bool)],
    ) -> Self {
        egui_material_icons::initialize(&cc.egui_ctx);
        cc.egui_ctx.set_zoom_factor(zoom_factor);

        let settings = AppSettings::load();
        let mode_toast_hide_requested = Arc::new(AtomicBool::new(false));
        let next_mouse_toast_hide_requested = Arc::new(AtomicBool::new(false));

        let mut app = Self {
            settings: settings.clone(),
            workspace: Default::default(),
            workspace_file: None,
            load_windows: false,
            first_draw: true,
            in_fullscreen: false,
            occluded: false,
            in_zen_mode: false,
            pre_fullscreen_mouse_mode: None,
            pre_iie_mouse_mode: None,
            mouse_rel_remainder: egui::Vec2::ZERO,
            mouse_grabbed: false,
            mouse_grab_applied: false,
            mouse_grab_hint_shown: false,
            capture_shortcut: Default::default(),
            mouse_button_down: false,
            mouse_right_button_down: false,
            power_key_down: false,

            wev_recv,
            mode_toast_hide_requested: mode_toast_hide_requested.clone(),
            next_mouse_toast_hide_requested: next_mouse_toast_hide_requested.clone(),
            toasts: egui_toast::Toasts::new()
                .anchor(egui::Align2::CENTER_BOTTOM, (0.0, -30.0))
                .direction(egui::Direction::BottomUp)
                .custom_contents(ToastKind::Info, Self::draw_toast)
                .custom_contents(ToastKind::Warning, Self::draw_toast)
                .custom_contents(ToastKind::Error, Self::draw_toast)
                .custom_contents(ToastKind::Success, Self::draw_toast)
                .custom_contents(Self::MODE_TOAST_KIND, move |ui, toast| {
                    Self::draw_hideable_toast(ui, toast, &mode_toast_hide_requested)
                })
                .custom_contents(Self::NEXT_MOUSE_TOAST_KIND, move |ui, toast| {
                    Self::draw_hideable_toast(ui, toast, &next_mouse_toast_hide_requested)
                }),
            egui_ctx: cc.egui_ctx.clone(),
            displays: vec![FramebufferWidget::new(&cc.egui_ctx)],
            registers: RegistersWidget::new(),
            breakpoints: BreakpointsWidget::default(),
            memory: MemoryViewerWidget::default(),
            watchpoints: WatchpointsWidget::default(),
            last_stop_cycles: 0,
            instruction_history: InstructionHistoryWidget::default(),
            systrap_history: SystrapHistoryWidget::default(),
            terminal: Default::default(),
            disassembly: DisassemblyWidget::new(),

            hdd_dialog: SnowFileDialog::new()
                .add_filter("HDD images", &["img", "hda"])
                .add_save_extension("Device image", "img")
                .default_save_extension("Device image")
                .opening_mode(egui_file_dialog::OpeningMode::LastVisitedDir)
                .initial_directory(Self::default_dir())
                .storage(settings.fd_hdd),
            hdd_dialog_target: Default::default(),
            cdrom_dialog: SnowFileDialog::new()
                .add_filter("CD-ROM images", &["iso", "toast", "cue"])
                .opening_mode(egui_file_dialog::OpeningMode::LastVisitedDir)
                .initial_directory(Self::default_dir())
                .storage(settings.fd_cdrom),
            cdrom_dialog_idx: 0,
            cdrom_files_dialog: SnowFileDialog::new()
                .opening_mode(egui_file_dialog::OpeningMode::LastVisitedDir)
                .initial_directory(Self::default_dir())
                .storage(settings.fd_cdrom_files),
            cdrom_folder_dialog: SnowFileDialog::new()
                .opening_mode(egui_file_dialog::OpeningMode::LastVisitedDir)
                .initial_directory(Self::default_dir())
                .storage(settings.fd_cdrom_folder),
            floppy_dialogs: HashMap::new(),
            floppy_dialog_images: FloppyImages::Mac,
            floppy_dialog_writable: true,
            iie_joystick: None,
            joy_mapping_open: false,
            joy_capture: None,
            record_dialog: SnowFileDialog::new()
                .allow_path_edit_to_save_file_without_extension(false)
                .add_save_extension("Snow recording", "snowr")
                .default_save_extension("Snow recording")
                .add_filter("Snow recording", &["snowr"])
                .opening_mode(egui_file_dialog::OpeningMode::LastVisitedDir)
                .initial_directory(Self::default_dir())
                .storage(settings.fd_record),
            floppy_dialog_target: FloppyDialogTarget::Load(String::new(), String::new()),
            floppy_dialog_last: None,
            floppy_dialog_last_image: None,
            floppy_dialog_last_type: None,
            floppy_wp_default: false,
            floppy_dialog_wp: false,
            floppy_dialog_wb: false,
            floppy_dialog_wb_possible: None,
            lisa_disk_limit_default: true,
            lisa_disk_dialog_limit: true,
            workspace_dialog: SnowFileDialog::new()
                .add_filter("Snow workspace", &["snoww"])
                .add_save_extension("Snow workspace", "snoww")
                .default_save_extension("Snow workspace")
                .opening_mode(egui_file_dialog::OpeningMode::LastVisitedDir)
                .initial_directory(Self::default_dir())
                .storage(settings.fd_workspace),
            create_disk_dialog: Default::default(),
            disk_options_dialog: Default::default(),
            #[cfg(feature = "ethernet_nat")]
            nat_dialog: Default::default(),
            #[cfg(feature = "ethernet_nat")]
            host_dns: (None, None),
            model_dialog: Default::default(),
            model_dialog_prefill_pending: false,
            about_dialog: AboutDialog::new(&cc.egui_ctx),
            state_dialog: SnowFileDialog::new()
                .add_filter("Snow state file", &["snows"])
                .add_save_extension("Snow state file", "snows")
                .default_save_extension("Snow state file")
                .opening_mode(egui_file_dialog::OpeningMode::LastVisitedDir)
                .initial_directory(Self::default_dir())
                .storage(settings.fd_state),
            state_dialog_last: None,
            state_dialog_last_header: None,
            state_dialog_screenshot: cc.egui_ctx.load_texture(
                "state_screenshot",
                egui::ColorImage::filled([0, 0], egui::Color32::BLACK),
                egui::TextureOptions::LINEAR,
            ),
            shared_dir_dialog: SnowFileDialog::new()
                .opening_mode(egui_file_dialog::OpeningMode::LastVisitedDir)
                .initial_directory(Self::default_dir())
                .storage(settings.fd_shared_dir),
            #[cfg(feature = "afp_server")]
            afp_dir_dialog: SnowFileDialog::new()
                .opening_mode(egui_file_dialog::OpeningMode::LastVisitedDir)
                .initial_directory(Self::default_dir())
                .storage(settings.fd_afp_dir),
            #[cfg(feature = "ethernet")]
            pcap_capture_dialog: SnowFileDialog::new()
                .add_filter("PCAP files", &["pcap", "cap"])
                .add_save_extension("PCAP file", "pcap")
                .default_save_extension("pcap")
                .initial_directory(Self::default_dir()),
            #[cfg(feature = "ethernet")]
            pcap_capture_dialog_target: Default::default(),

            error_dialog_open: false,
            error_string: String::new(),
            #[cfg(feature = "afp_server")]
            afp_advanced_open: false,
            #[cfg(feature = "afp_server")]
            afp_advanced_snapshot: Default::default(),
            #[cfg(feature = "afp_server")]
            afp_replaced_bridge: None,
            confirm_dialog: ConfirmDialog::new(),
            pending_confirm: PendingConfirm::None,
            ui_active: true,
            last_running: false,
            last_iie_in_front: false,

            // Snowflakes
            snowflakes: Vec::new(),
            last_snowflake_time: Instant::now(),
            snowflake_spawn_timer: 0.0,

            emu: EmulatorState::default(),
            ff_on: false,
            dynamic_ff_input_time: None,

            floppy_rpm_adjustment: HashMap::new(),

            temp_files: vec![],

            quick_states: Default::default(),

            pending_serial_bridges: [
                serial_bridge_a.and_then(Self::parse_serial_bridge_mode),
                serial_bridge_b.and_then(Self::parse_serial_bridge_mode),
            ],

            serial_bridges_applied: false,

            type_clipboard_queue: VecDeque::new(),
            type_clipboard_delay: 0,
        };

        if let Some(filename) = initial_file {
            let path = Path::new(&filename);
            if path
                .extension()
                .unwrap_or_default()
                .eq_ignore_ascii_case("snoww")
            {
                app.load_workspace(Some(path));
            } else if path
                .extension()
                .unwrap_or_default()
                .eq_ignore_ascii_case("rom")
            {
                app.load_rom_and_report(
                    path,
                    None,
                    vec![],
                    None,
                    &EmulatorInitArgs::default(),
                    None,
                );
            }
            if fullscreen {
                app.enter_fullscreen(&cc.egui_ctx);
            } else if zen {
                app.enter_zen_mode();
            }

            // Load floppy images from CLI args (only if emulator was initialized). They are
            // loaded as given, without questions: the machine is already running.
            if app.emu.is_initialized() {
                let writeback = WritebackRequest::SettingsNoQuestion;
                for (floppy_path, wp) in floppies {
                    let path = Path::new(floppy_path);
                    if !app.request_load_floppy_firstfree(path, *wp, writeback) {
                        log::warn!(
                            "Failed to load floppy '{}': no available drives",
                            path.display()
                        );
                    }
                }
            }
        }

        #[cfg(debug_assertions)]
        {
            app.toasts.add(Toast::default()
                .text("You are running a DEBUG BUILD of Snow which will be very, very SLOW!\n\nSee docs/BUILDING.md for instructions on building Snow in release mode")
                .options(ToastOptions::default())
                .kind(ToastKind::Warning));
        }

        app
    }

    fn enter_fullscreen(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
        self.in_fullscreen = true;
        if self.settings.auto_relative_mouse_fullscreen && self.emu.is_initialized() {
            let current = self.emu.mouse_mode();
            if current != MouseMode::Disabled {
                self.pre_fullscreen_mouse_mode = Some(current);
                self.emu.set_mouse_mode(MouseMode::RelativeHw);
                self.grab_mouse(ctx);
            }
        }
        if !self.settings.hide_mode_toasts {
            self.toasts.add(
                egui_toast::Toast::default()
                    .kind(ToastKind::Custom(Self::MODE_TOAST_KIND))
                    .text(format!(
                        "{} to exit fullscreen or other actions",
                        self.right_click_label()
                    ))
                    .options(
                        egui_toast::ToastOptions::default()
                            .duration(Self::TOAST_DURATION)
                            .show_progress(true),
                    ),
            );
        }
    }

    fn exit_fullscreen(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        self.in_fullscreen = false;
        self.release_mouse_grab();
        if let Some(mode) = self.pre_fullscreen_mouse_mode.take() {
            self.emu.set_mouse_mode(mode);
        }
        self.update_iie_mouse(ctx);
    }

    /// Uses the relative mouse while the Apple IIe Card is in front: the IIe
    /// takes its mouse moves from ADB, which the absolute mouse doesn't drive
    fn update_iie_mouse(&mut self, ctx: &egui::Context) {
        if self.settings.auto_relative_mouse_iie && self.emu.iie_in_front() {
            if self.pre_iie_mouse_mode.is_none() && self.emu.mouse_mode() == MouseMode::Absolute {
                self.pre_iie_mouse_mode = Some(MouseMode::Absolute);
                self.emu.set_mouse_mode(MouseMode::RelativeHw);
                self.grab_mouse(ctx);
            }
        } else if let Some(mode) = self.pre_iie_mouse_mode.take() {
            if self.pre_fullscreen_mouse_mode.is_some() {
                // Fullscreen keeps the relative mouse, and restores the mode on exit
                self.pre_fullscreen_mouse_mode = Some(mode);
            } else if self.emu.mouse_mode() == MouseMode::RelativeHw {
                self.release_mouse_grab();
                self.emu.set_mouse_mode(mode);
            }
        }
    }

    fn enter_zen_mode(&mut self) {
        self.in_zen_mode = true;
        if !self.settings.hide_mode_toasts {
            self.toasts.add(
                egui_toast::Toast::default()
                    .kind(ToastKind::Custom(Self::MODE_TOAST_KIND))
                    .text(format!("{} for actions", self.right_click_label()))
                    .options(
                        egui_toast::ToastOptions::default()
                            .duration(Self::TOAST_DURATION)
                            .show_progress(true),
                    ),
            );
        }
    }

    fn exit_zen_mode(&mut self) {
        self.in_zen_mode = false;
    }

    fn is_ui_hidden(&self) -> bool {
        self.in_fullscreen || self.in_zen_mode
    }

    /// Whether the machine gets the right mouse button: a NeXT does, in relative mode. Its
    /// tablet, the absolute mode, has no such button. Snow's own right-click is then
    /// Ctrl+right-click.
    fn machine_has_right_button(&self) -> bool {
        self.emu.get_model().is_some_and(MacModel::is_next) && self.emu.is_mouse_relative()
    }

    /// Snow's own right-click, as toasts name it
    fn right_click_label(&self) -> &'static str {
        if self.machine_has_right_button() {
            "CTRL+RIGHT-CLICK"
        } else {
            "RIGHT-CLICK"
        }
    }

    /// Tells the user of a NeXT how to get the mouse back. Shown when the relative mode starts,
    /// with the machine or later: once the mouse is captured, the buttons of a toast can't be
    /// clicked.
    fn show_next_mouse_toast(&mut self) {
        if !self.machine_has_right_button() || self.settings.hide_next_mouse_toast {
            return;
        }
        self.toasts.add(
            Toast::default()
                .kind(ToastKind::Custom(Self::NEXT_MOUSE_TOAST_KIND))
                .text(format!(
                    "The right mouse button goes to the NeXT.\n\
                     CTRL+RIGHT-CLICK or {CAPTURE_SHORTCUT} releases the mouse."
                ))
                .options(
                    ToastOptions::default()
                        .duration(Self::NEXT_MOUSE_TOAST_DURATION)
                        .show_progress(true),
                ),
        );
    }

    /// Whether the mouse can be grabbed right now.
    ///
    /// Grabbing only makes sense in relative mouse mode.
    fn can_grab_mouse(&self) -> bool {
        self.settings.mouse_capture && self.emu.is_running() && self.emu.is_mouse_relative()
    }

    /// Whether mouse input currently reaches the machine.
    fn mouse_input_active(&self, ctx: &egui::Context) -> bool {
        if self.can_grab_mouse() {
            return self.mouse_grabbed;
        }

        ctx.pointer_latest_pos()
            .and_then(|p| self.get_machine_mouse_pos(p))
            .is_some_and(|(display, _)| self.display_in_use(display))
            || (self.in_fullscreen && self.emu.is_mouse_relative())
    }

    /// Whether the guest uses a display: with several displays and the absolute mouse, the
    /// ones it made active
    fn display_in_use(&self, display: usize) -> bool {
        let active = |screen: &GuestScreen| screen.display == display && screen.active;
        self.displays.len() == 1
            || self.emu.is_mouse_relative()
            || self.emu.screens().iter().any(active)
    }

    /// Grabs the mouse, confining the host cursor to the window.
    fn grab_mouse(&mut self, ctx: &egui::Context) {
        if self.mouse_grabbed || !self.can_grab_mouse() {
            return;
        }
        self.mouse_grabbed = true;

        // Close menus
        egui::Popup::close_all(ctx);

        // In fullscreen the mode toast already tells the user about right-clicking
        if !self.mouse_grab_hint_shown && !self.settings.hide_mode_toasts && !self.in_fullscreen {
            // Show once per session
            self.mouse_grab_hint_shown = true;
            self.toasts.add(
                egui_toast::Toast::default()
                    // Don't show the 'dont show again' button because the user can't click it anyway.
                    .kind(ToastKind::Info)
                    .text(format!(
                        "{} or {CAPTURE_SHORTCUT} to release the mouse",
                        self.right_click_label()
                    ))
                    .options(
                        egui_toast::ToastOptions::default()
                            .duration(Self::TOAST_DURATION)
                            .show_progress(true),
                    ),
            );
        }
    }

    /// Releases the mouse grab, if any.
    fn release_mouse_grab(&mut self) {
        self.mouse_grabbed = false;
    }

    /// Syncs the requested grab state to the windowing system.
    fn update_mouse_grab(&mut self, ctx: &egui::Context) {
        #[cfg(target_os = "macos")]
        const GRAB_MODE: egui::CursorGrab = egui::CursorGrab::Locked;
        #[cfg(not(target_os = "macos"))]
        const GRAB_MODE: egui::CursorGrab = egui::CursorGrab::Confined;

        self.mouse_grabbed &= self.can_grab_mouse();

        let grab = self.mouse_grabbed && self.ui_active;
        if grab != self.mouse_grab_applied {
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(if grab {
                GRAB_MODE
            } else {
                egui::CursorGrab::None
            }));
            self.mouse_grab_applied = grab;
        }
    }

    /// Scales relative mouse motion by the configured mouse speed, and on the Lisa by
    /// LISA_MOUSE_SCALE
    fn apply_mouse_speed(&mut self, relpos: egui::Pos2) -> egui::Pos2 {
        if !self.emu.is_mouse_relative() {
            return relpos;
        }

        let speed = if self.emu.get_model().is_some_and(MacModel::is_lisa) {
            self.settings.relative_mouse_speed * LISA_MOUSE_SCALE
        } else {
            self.settings.relative_mouse_speed
        };
        let scaled = egui::Vec2::new(relpos.x * speed, relpos.y * speed) + self.mouse_rel_remainder;
        let whole = egui::Vec2::new(scaled.x.trunc(), scaled.y.trunc());
        self.mouse_rel_remainder = scaled - whole;
        whole.to_pos2()
    }

    /// Draws a toast with a button that raises `hide_flag`, to never show it again
    fn draw_hideable_toast(
        ui: &mut egui::Ui,
        toast: &mut Toast,
        hide_flag: &AtomicBool,
    ) -> egui::Response {
        egui::Frame::window(ui.style())
            .inner_margin(10.0)
            .stroke(egui::Stroke::NONE)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(toast.text.clone());
                    if ui.button("Do not show again").clicked() {
                        hide_flag.store(true, Ordering::Relaxed);
                        toast.close();
                    }
                    if ui.button(toast.style.close_button_text.clone()).clicked() {
                        toast.close();
                    }
                });
            })
            .response
    }

    /// Draws a toast as egui-toast does, except that its text wraps at `TOAST_TEXT_WIDTH`
    fn draw_toast(ui: &mut egui::Ui, toast: &mut Toast) -> egui::Response {
        let response = egui::Frame::window(ui.style())
            .inner_margin(10.0)
            .stroke(egui::Stroke::NONE)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if toast.options.show_icon {
                        ui.label(match toast.kind {
                            ToastKind::Warning => toast.style.warning_icon.clone(),
                            ToastKind::Error => toast.style.error_icon.clone(),
                            ToastKind::Success => toast.style.success_icon.clone(),
                            _ => toast.style.info_icon.clone(),
                        });
                    }
                    ui.set_max_width(Self::TOAST_TEXT_WIDTH);
                    ui.add(egui::Label::new(toast.text.clone()).wrap());
                    if ui.button(toast.style.close_button_text.clone()).clicked() {
                        toast.close();
                    }
                })
            })
            .response;
        if toast.options.show_progress {
            let mut bar = response.rect;
            bar.set_top(bar.bottom() - 2.0);
            bar.set_width(bar.width() * toast.options.progress() as f32);
            let corners = egui::CornerRadius {
                nw: 0,
                ne: 0,
                ..ui.visuals().window_corner_radius
            };
            ui.painter().with_clip_rect(bar).rect_filled(
                response.rect,
                corners,
                ui.visuals().text_color(),
            );
        }
        ui.painter().rect_stroke(
            response.rect,
            ui.visuals().window_corner_radius,
            ui.visuals().window_stroke,
            egui::StrokeKind::Inside,
        );
        response
    }

    /// Warns of an image larger than a hard disk on the parallel port of a Lisa reports
    fn warn_lisa_disk_size(&mut self, bus: &str, path: &Path) {
        if bus != bus_id::LISA_PARALLEL {
            return;
        }
        if let Some(s) = crate::util::mac::lisa_disk_sizecheck(path) {
            self.toasts.add(
                Toast::default()
                    .text(s)
                    .options(ToastOptions::default())
                    .kind(ToastKind::Warning),
            );
        }
    }

    /// Attaches a hard disk with this image to an empty slot
    fn attach_hdd(&self, bus: &str, slot: &str, config: HardDiskConfig) {
        if bus != bus_id::SCSI {
            self.emu.attach_hdd(bus, slot, config);
        } else if let (Ok(id), Some(path)) = (slot.parse(), &config.media) {
            self.emu.scsi_attach_hdd(id, path);
        }
    }

    fn try_create_image(&self, result: &DiskImageDialogResult) -> Result<()> {
        if result.filename.try_exists()? {
            bail!(
                "Cowardly refusing to overwrite existing file. Delete the file first, or choose a different filename."
            );
        }

        {
            let mut file = File::create(result.filename.clone())?;
            file.seek(SeekFrom::Start(result.size as u64 - 1))?;
            file.write_all(&[0])?;
            file.flush()?;
        }
        if self.emu.device_status(&result.bus, &result.slot).is_some() {
            // A drive that can't be removed takes the new image
            self.emu
                .load_hard_disk(&result.bus, &result.slot, &result.filename);
        } else {
            let config = HardDiskConfig {
                media: Some(result.filename.clone()),
                full_size: result.limited == Some(false),
                ..Default::default()
            };
            self.attach_hdd(&result.bus, &result.slot, config);
        }
        Ok(())
    }

    fn draw_menubar(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("Workspace", |ui| {
                ui.set_min_width(Self::SUBMENU_WIDTH);

                if ui.button("New workspace").clicked() {
                    self.load_workspace(None);
                    self.update_titlebar(ctx);
                }
                if ui.button("Load workspace").clicked() {
                    self.workspace_dialog
                        .pick_file(self.settings.native_file_dialogs);
                }
                ui.separator();
                if ui.button("Save workspace").clicked() {
                    if let Some(path) = self.workspace_file.clone() {
                        self.save_workspace(&path);
                    } else {
                        self.workspace_dialog
                            .save_file(self.settings.native_file_dialogs);
                    }
                }
                if ui.button("Save workspace as...").clicked() {
                    self.workspace_dialog
                        .save_file(self.settings.native_file_dialogs);
                }
                ui.separator();
                ui.menu_button("Recent workspaces", |ui| {
                    ui.set_min_width(Self::SUBMENU_WIDTH);
                    for (i, path, display_name) in self.settings.get_recent_workspaces_for_display()
                    {
                        if ui.button(format!("{}: {}", i, display_name)).clicked() {
                            self.load_workspace(Some(&path));
                            self.update_titlebar(ctx);
                        }
                    }
                    if self.settings.recent_workspaces.is_empty() {
                        ui.weak("No recent workspaces");
                    }
                });
                ui.separator();
                if ui.button("Exit").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Machine", |ui| {
                ui.set_min_width(Self::SUBMENU_WIDTH);
                if ui.button("Load ROM...").clicked() {
                    self.open_model_dialog();
                }
                if self.emu.is_initialized() {
                    if ui.button("Reset").clicked() {
                        self.emu.reset();
                        if self.settings.run_on_reset {
                            self.emu.run();
                        }
                    }

                    if self.emu.is_running() && ui.button("Stop").clicked() {
                        self.emu.stop();
                    } else if !self.emu.is_running() && ui.button("Run").clicked() {
                        self.emu.run();
                    }
                    if ui.button("Single step").clicked() {
                        self.emu.step();
                    }
                    if ui.button("Step over").clicked() {
                        self.emu.step_over();
                    }
                    if ui.button("Step out").clicked() {
                        self.emu.step_out();
                    }

                    ui.separator();
                    if ui.button("Programmers key").clicked() {
                        self.emu.progkey();
                    }
                    if self.emu.get_model().is_some_and(MacModel::is_lisa)
                        && ui.button("On-off button").clicked()
                    {
                        self.emu.lisa_on_off_button();
                    }
                    if self.emu.get_model().is_some_and(MacModel::has_adb)
                        && ui
                            .add_enabled(self.emu.is_running(), egui::Button::new("Power key"))
                            .clicked()
                    {
                        self.emu.power_key();
                    }

                    if let Some(joy) = &mut self.iie_joystick
                        && joy.emulation()
                    {
                        ui.separator();
                        let mut on = joy.keys_on();
                        if ui
                            .checkbox(&mut on, "Apple IIe joystick keys (Scroll Lock)")
                            .on_hover_text(joy.help())
                            .changed()
                        {
                            joy.set_keys_on(on);
                        }
                    }
                    if self.iie_joystick.is_some()
                        && ui.button("Apple IIe joystick mapping...").clicked()
                    {
                        self.joy_mapping_open = true;
                    }

                    ui.separator();
                    ui.menu_button("Mouse emulation", |ui| {
                        let current = self.emu.mouse_mode();
                        let model = self.emu.get_model();
                        let next = model.is_some_and(|m| m.is_next());
                        let lisa = model.is_some_and(MacModel::is_lisa);
                        // A NeXT's absolute mode is the tablet
                        let absolute_possible = !lisa && (!next || self.emu.next_tablet());
                        for mode in MouseMode::iter() {
                            let label = model.map_or_else(|| mode.to_string(), |m| mode.label(m));
                            let enabled = mode != MouseMode::Absolute || absolute_possible;
                            if ui
                                .add_enabled(enabled, egui::RadioButton::new(current == mode, label))
                                .on_disabled_hover_text(explain_no_absolute_mouse(next))
                                .clicked()
                            {
                                self.emu.set_mouse_mode(mode);
                                self.show_next_mouse_toast();
                            }
                        }
                    });
                }
            });

            ui.menu_button("State", |ui| {
                ui.set_min_width(Self::SUBMENU_WIDTH);
                if ui.button("Load state from file...").clicked() {
                    self.state_dialog
                        .pick_file(self.settings.native_file_dialogs);
                }
                if ui
                    .add_enabled(
                        self.emu.is_initialized(),
                        egui::Button::new("Save state to file..."),
                    )
                    .clicked()
                {
                    self.state_dialog
                        .save_file(self.settings.native_file_dialogs);
                }
                ui.separator();
                ui.strong("Quick load states");
                let mut load_file = None;
                for (i, p) in self.quick_states.iter().map(|p| p.as_ref()).enumerate() {
                    if ui
                        .add_enabled(
                            self.quick_states[i].is_some(),
                            egui::Button::new(format!("Quick state #{}", i + 1)),
                        )
                        .clicked()
                    {
                        load_file = Some(p.unwrap().clone());
                    }
                }
                if let Some(p) = load_file {
                    self.load_statefile(p);
                }
                ui.separator();
                ui.strong("Quick save states");
                for (i, p) in self.quick_states.iter_mut().enumerate() {
                    if ui
                        .add_enabled(
                            self.emu.is_initialized(),
                            egui::Button::new(format!("Quick state #{}", i + 1)),
                        )
                        .clicked()
                    {
                        let mut path = env::temp_dir();
                        path.push(format!(
                            "snow_quickstate_{}_{}.snows",
                            std::process::id(),
                            i
                        ));
                        if !self.temp_files.contains(&path) {
                            self.temp_files.push(path.clone());
                        }
                        self.emu.save_state(&path, None);
                        *p = Some(path);
                    }
                }
                ui.separator();
                ui.checkbox(
                    &mut self.workspace.pause_on_state_load,
                    "Pause emulator after state load",
                );
            });

            if self.emu.is_initialized() {
                ui.menu_button("Devices", |ui| {
                    ui.set_min_width(Self::SUBMENU_WIDTH);
                    self.draw_menu_floppies(ui);
                    if let Some(slots) = self.emu.scsi_slots() {
                        ui.separator();
                        for slot in &slots {
                            self.draw_scsi_target_menu(ui, slot, true);
                        }
                        ui.separator();
                        if ui.button("Detach all SCSI targets").clicked() {
                            for slot in slots.iter().filter(|slot| slot.device.is_some()) {
                                self.emu.scsi_detach_target(slot.id);
                            }
                        }
                    }
                    self.draw_menu_other_devices(ui);
                });
            }
            ui.menu_button("Ports", |ui| {
                ui.set_min_width(Self::SUBMENU_WIDTH);
                ui.menu_button(
                    format!(
                        "{} Channel A (modem)",
                        egui_material_icons::icons::ICON_CABLE
                    ),
                    |ui| {
                        ui.set_min_width(Self::SUBMENU_WIDTH);
                        ui.checkbox(&mut self.workspace.terminal_open[0], "Terminal");
                        ui.separator();
                        self.draw_serial_bridge_menu(ui, SccCh::A);
                    },
                );
                ui.menu_button(
                    format!(
                        "{} Channel B (printer)",
                        egui_material_icons::icons::ICON_CABLE
                    ),
                    |ui| {
                        ui.set_min_width(Self::SUBMENU_WIDTH);
                        ui.checkbox(&mut self.workspace.terminal_open[1], "Terminal");
                        ui.separator();
                        // The NeXT's tablet holds port B
                        let tablet = self.emu.next_tablet();
                        ui.add_enabled_ui(!tablet, |ui| {
                            self.draw_serial_bridge_menu(ui, SccCh::B);
                        })
                        .response
                        .on_disabled_hover_text("The tablet is attached to this port");
                    },
                );
            });
            ui.menu_button("Tools", |ui| {
                ui.set_min_width(Self::SUBMENU_WIDTH);
                ui.menu_button("File sharing", |ui| {
                    ui.set_min_width(Self::SUBMENU_WIDTH + 100.0);
                    ui.label("Shared folder:");
                    let mut shared_dir_str = self
                        .workspace
                        .get_shared_dir()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default();
                    ui.add_enabled(false, egui::TextEdit::singleline(&mut shared_dir_str));
                    if ui
                        .add_enabled(
                            self.emu.is_initialized(),
                            egui::Button::new("Select folder..."),
                        )
                        .clicked()
                    {
                        self.shared_dir_dialog
                            .pick_directory(self.settings.native_file_dialogs);
                    }
                    ui.separator();
                    if ui
                        .add_enabled(
                            !shared_dir_str.is_empty(),
                            egui::Button::new("Disable sharing"),
                        )
                        .clicked()
                    {
                        self.workspace.set_shared_dir(None);
                        self.emu.set_shared_dir(None);
                    }
                    ui.separator();
                    if ui
                        .add_enabled(
                            self.emu.is_initialized(),
                            egui::Button::new("Insert toolbox floppy"),
                        )
                        .clicked()
                    {
                        self.emu.load_toolbox_floppy();
                    }
                });
                ui.separator();
                #[cfg(feature = "afp_server")]
                {
                    ui.menu_button("Network File Sharing…", |ui| {
                        ui.set_min_width(Self::SUBMENU_WIDTH + 120.0);
                        self.draw_afp_menu(ui);
                    });
                    ui.separator();
                }
                if ui
                    .add_enabled(
                        self.emu.is_initialized(),
                        egui::Button::new("Take screenshot"),
                    )
                    .clicked()
                {
                    self.screenshot();
                }
                if ui
                    .add_enabled(
                        self.emu.is_initialized(),
                        egui::Button::new("Copy emulator clipboard to host"),
                    )
                    .clicked()
                {
                    self.copy_from_emulator();
                }
                if ui
                    .add_enabled(
                        self.emu.is_running() && self.type_clipboard_queue.is_empty(),
                        egui::Button::new("Type host clipboard contents"),
                    )
                    .clicked()
                {
                    self.type_clipboard();
                }
                ui.separator();
                if !self.emu.is_recording_input() {
                    if ui
                        .add_enabled(
                            self.emu.is_initialized(),
                            egui::Button::new("Record input..."),
                        )
                        .clicked()
                    {
                        self.record_dialog
                            .save_file(self.settings.native_file_dialogs);
                    }
                    if ui
                        .add_enabled(
                            self.emu.is_initialized(),
                            egui::Button::new("Replay recording..."),
                        )
                        .clicked()
                    {
                        self.record_dialog
                            .pick_file(self.settings.native_file_dialogs);
                    }
                } else if ui.button("Stop recording").clicked() {
                    self.emu.record_input_end();
                }
            });
            ui.menu_button("Options", |ui| {
                ui.set_min_width(Self::SUBMENU_WIDTH);
                if ui
                    .checkbox(
                        &mut self.settings.native_file_dialogs,
                        "Native file dialogs",
                    )
                    .clicked()
                {
                    self.settings.save();
                }
                if ui
                    .checkbox(
                        &mut self.settings.hide_mode_toasts,
                        "Hide fullscreen/zen mode toasts",
                    )
                    .clicked()
                {
                    self.settings.save();
                }
                if ui
                    .checkbox(
                        &mut self.settings.hide_next_mouse_toast,
                        "Hide NeXT mouse toast",
                    )
                    .clicked()
                {
                    self.settings.save();
                }
                ui.separator();
                ui.menu_button("Input", |ui| {
                    ui.set_min_width(Self::SUBMENU_WIDTH);
                    if ui
                        .checkbox(
                            &mut self.settings.auto_relative_mouse_fullscreen,
                            "Use relative mouse in fullscreen",
                        )
                        .on_hover_text(
                            "Automatically switch to relative mouse mode when entering fullscreen",
                        )
                        .clicked()
                    {
                        self.settings.save();
                    }
                    if ui
                        .checkbox(
                            &mut self.settings.auto_relative_mouse_iie,
                            "Use relative mouse in the Apple IIe",
                        )
                        .on_hover_text(
                            "Switch to relative mouse mode while the Apple IIe Card is in front",
                        )
                        .clicked()
                    {
                        self.settings.save();
                        self.update_iie_mouse(ctx);
                    }
                    if ui
                        .checkbox(
                            &mut self.settings.mouse_capture,
                            "Capture mouse (relative mode)",
                        )
                        .on_hover_text(format!(
                            "In relative mouse mode, confine the mouse cursor to the window. \
                            Click the screen to capture the mouse, right-click to release it \
                            (Ctrl+right-click on a NeXT). {CAPTURE_SHORTCUT} does both."
                        ))
                        .clicked()
                    {
                        self.settings.save();
                    }
                    ui.label("Relative mouse speed");
                    if ui
                        .add(
                            egui::Slider::new(
                                &mut self.settings.relative_mouse_speed,
                                0.25_f32..=4.0_f32,
                            )
                            .step_by(0.05)
                            .suffix("x"),
                        )
                        .on_hover_text("Multiplier applied to mouse motion in relative mouse mode")
                        .changed()
                    {
                        self.settings.save();
                    }
                    ui.menu_button("Map alternate Cmd key", |ui| {
                        let prev = self.settings.cmd_key_mapping;
                        ui.radio_value(
                            &mut self.settings.cmd_key_mapping,
                            CmdKeyMapping::Disabled,
                            "Disabled",
                        );
                        ui.radio_value(
                            &mut self.settings.cmd_key_mapping,
                            CmdKeyMapping::RightAlt,
                            "Right Alt",
                        );
                        ui.radio_value(
                            &mut self.settings.cmd_key_mapping,
                            CmdKeyMapping::RightCtrl,
                            "Right Ctrl",
                        );
                        if self.settings.cmd_key_mapping != prev {
                            self.settings.save();
                        }
                    });
                });
                ui.menu_button("Speed", |ui| {
                    ui.set_min_width(Self::SUBMENU_WIDTH);
                    if ui
                        .checkbox(
                            &mut self.settings.fastforward_limit_enabled,
                            "Limit fast-forward speed",
                        )
                        .on_hover_text("Limits the speed increase when using fast-forward mode")
                        .clicked()
                    {
                        self.settings.save();
                        if self.ff_on && self.dynamic_ff_input_time.is_none() {
                            self.emu.set_speed(self.ff_target_speed());
                        }
                    }
                    ui.add_enabled_ui(self.settings.fastforward_limit_enabled, |ui| {
                        if ui
                            .add(
                                egui::Slider::new(
                                    &mut self.settings.fastforward_limit,
                                    1.0_f64..=10.0_f64,
                                )
                                .step_by(0.5)
                                .suffix("x"),
                            )
                            .changed()
                        {
                            self.settings.save();
                            if self.ff_on && self.dynamic_ff_input_time.is_none() {
                                self.emu.set_speed(self.ff_target_speed());
                            }
                        }
                    });
                    if ui
                        .checkbox(
                            &mut self.settings.dynamic_fastforward,
                            "Dynamic fast-forward",
                        )
                        .on_hover_text(
                            "Pauses fast-forward mode momentarily on keyboard/mouse input \
                            to make controlling the system easier",
                        )
                        .clicked()
                    {
                        self.settings.save();
                        if !self.settings.dynamic_fastforward
                            && self.dynamic_ff_input_time.is_some()
                        {
                            // Was disabled mid-slowdown, resume FF immediately
                            self.emu.set_speed(self.ff_target_speed());
                            self.dynamic_ff_input_time = None;
                        }
                    }
                });
                ui.menu_button("Floppy", |ui| {
                    ui.set_min_width(Self::SUBMENU_WIDTH);
                    ui.menu_button("Writeback", |ui| {
                        ui.set_min_width(Self::SUBMENU_WIDTH);
                        let prev = self.settings.writeback_mode;
                        ui.radio_value(
                            &mut self.settings.writeback_mode,
                            PromptChoice::Ask,
                            "Ask each time",
                        );
                        ui.radio_value(
                            &mut self.settings.writeback_mode,
                            PromptChoice::Always,
                            "Always enable",
                        );
                        ui.radio_value(
                            &mut self.settings.writeback_mode,
                            PromptChoice::Never,
                            "Never enable",
                        );
                        if self.settings.writeback_mode != prev {
                            self.settings.save();
                        }
                    });
                    ui.menu_button("Convert to MOOF", |ui| {
                        ui.set_min_width(Self::SUBMENU_WIDTH);
                        let prev = self.settings.convert_to_moof_mode;
                        ui.radio_value(
                            &mut self.settings.convert_to_moof_mode,
                            PromptChoice::Ask,
                            "Ask each time",
                        );
                        ui.radio_value(
                            &mut self.settings.convert_to_moof_mode,
                            PromptChoice::Always,
                            "Always convert",
                        );
                        ui.radio_value(
                            &mut self.settings.convert_to_moof_mode,
                            PromptChoice::Never,
                            "Never convert",
                        );
                        if self.settings.convert_to_moof_mode != prev {
                            self.settings.save();
                        }
                    });
                    if ui
                        .checkbox(
                            &mut self.settings.backup_on_writeback,
                            "Back up floppy image before enabling writeback",
                        )
                        .on_hover_text(
                            "Before writeback is enabled for a floppy image, copy it to a \
                             timestamped sibling file in the same directory.",
                        )
                        .clicked()
                    {
                        self.settings.save();
                    }
                });
                ui.menu_button("Debugger", |ui| {
                    ui.set_min_width(Self::SUBMENU_WIDTH);
                    if ui
                        .checkbox(
                            &mut self.settings.run_on_reset,
                            "Always run emulator on reset",
                        )
                        .on_hover_text(
                            "Always automatically run the emulator when reset is used in the debugger UI",
                        )
                        .clicked()
                    {
                        self.settings.save();
                    }
                });
            });
            ui.menu_button("View", |ui| {
                ui.set_min_width(Self::SUBMENU_WIDTH);
                ui.menu_button("UI scale", |ui| {
                    ui.set_min_width(Self::SUBMENU_WIDTH);
                    for z in Self::ZOOM_FACTORS {
                        if ui.button(format!("{:0.2}", z)).clicked() {
                            ctx.set_zoom_factor(z);
                        }
                    }
                });
                ui.separator();
                if self.emu.is_initialized() {
                    ui.add(
                        egui::Slider::new(&mut self.displays[0].scale, 0.5..=4.0)
                            .text("Display scale"),
                    );
                    ui.menu_button("Display position", |ui| {
                        ui.radio_value(
                            &mut self.workspace.framebuffer_mode,
                            FramebufferMode::CenteredHorizontally,
                            "Centered horizontally",
                        );
                        ui.radio_value(
                            &mut self.workspace.framebuffer_mode,
                            FramebufferMode::Centered,
                            "Centered",
                        );
                        ui.radio_value(
                            &mut self.workspace.framebuffer_mode,
                            FramebufferMode::Detached,
                            "Detached",
                        );
                    });
                    ui.menu_button("Scaling algorithm", |ui| {
                        ui.set_min_width(Self::SUBMENU_WIDTH);
                        for algorithm in ScalingAlgorithm::iter() {
                            ui.radio_value(
                                &mut self.displays[0].scaling_algorithm,
                                algorithm,
                                format!("{}", algorithm),
                            );
                        }
                    });

                    if ui
                        .add_enabled(
                            matches!(
                                self.emu.get_model(),
                                Some(MacModel::Early128K)
                                    | Some(MacModel::Early512K)
                                    | Some(MacModel::Early512Ke)
                                    | Some(MacModel::Plus)
                                    | Some(MacModel::SE)
                                    | Some(MacModel::SeFdhd)
                                    | Some(MacModel::Classic)
                            ),
                            egui::Checkbox::new(
                                &mut self.emu.debug_framebuffers,
                                "Show all framebuffers",
                            ),
                        )
                        .clicked()
                    {
                        self.emu.set_debug_framebuffers(self.emu.debug_framebuffers);
                    }
                    ui.add(egui::Checkbox::new(
                        &mut self.displays[0].shader_enabled,
                        "Shader effects",
                    ));
                    if self.displays[0].shader_enabled {
                        egui::containers::menu::SubMenuButton::new("Shader effect settings")
                            .config(
                                egui::containers::menu::MenuConfig::new()
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
                            )
                            .ui(ui, |ui| {
                                ui.set_min_width(Self::SUBMENU_WIDTH);

                                let mut move_action: Option<(usize, bool)> = None; // (index, move_up)
                                let mut remove_index: Option<usize> = None;
                                let mut add_shader: Option<crate::shader_pipeline::ShaderId> = None;

                                // Dynamically generate UI for each shader in the pipeline
                                let shader_count = self.displays[0].shader_config_count();
                                for i in 0..shader_count {
                                    let config = &mut self.displays[0].shader_configs_mut()[i];
                                    let heading = format!(
                                        "{}. {} ({})",
                                        i + 1,
                                        config.id.display_name(),
                                        if config.enabled {
                                            "enabled"
                                        } else {
                                            "disabled"
                                        }
                                    );
                                    ui.collapsing(heading, |ui| {
                                        ui.horizontal(|ui| {
                                            if ui
                                            .add_enabled(
                                                i > 0,
                                                egui::Button::new(
                                                    egui_material_icons::icons::ICON_ARROW_UPWARD,
                                                ),
                                            )
                                            .clicked()
                                        {
                                            move_action = Some((i, true));
                                        }

                                            if ui
                                            .add_enabled(
                                                i < shader_count - 1,
                                                egui::Button::new(
                                                    egui_material_icons::icons::ICON_ARROW_DOWNWARD,
                                                ),
                                            )
                                            .clicked()
                                        {
                                            move_action = Some((i, false));
                                        }

                                            if ui
                                                .button(egui_material_icons::icons::ICON_DELETE)
                                                .clicked()
                                            {
                                                remove_index = Some(i);
                                            }

                                            ui.checkbox(&mut config.enabled, "Enabled");
                                        });

                                        ui.separator();

                                        // Get cached parameter metadata
                                        let params = config.id.parameters();

                                        // Generate sliders for each parameter
                                        for param in params {
                                            let value = config
                                                .parameters
                                                .entry(param.name.clone())
                                                .or_insert(param.default);

                                            let mut slider =
                                                egui::Slider::new(value, param.min..=param.max)
                                                    .step_by(param.step as f64)
                                                    .text(&param.display_name);

                                            // Special formatter for MASK parameter
                                            if param.name == "MASK" {
                                                slider = slider.custom_formatter(|n, _| {
                                                    match n as i32 {
                                                        0 => "None".to_string(),
                                                        1 => "Aperture Grille".to_string(),
                                                        2 => "Aperture Grille Lite".to_string(),
                                                        3 => "Shadow Mask".to_string(),
                                                        _ => n.to_string(),
                                                    }
                                                });
                                            }

                                            ui.add(slider);
                                        }
                                    });
                                }

                                // Add shader menu
                                let available_shaders = self.displays[0].available_shaders();
                                if !available_shaders.is_empty() {
                                    ui.separator();
                                    ui.menu_button("Add shader", |ui| {
                                        ui.set_min_width(Self::SUBMENU_WIDTH);

                                        for id in available_shaders {
                                            if ui.button(id.display_name()).clicked() {
                                                add_shader = Some(id);
                                            }
                                        }
                                    });
                                }

                                if let Some((index, move_up)) = move_action {
                                    if move_up {
                                        self.displays[0].move_shader_up(index);
                                    } else {
                                        self.displays[0].move_shader_down(index);
                                    }
                                }
                                if let Some(index) = remove_index {
                                    self.displays[0].remove_shader(index);
                                }
                                if let Some(id) = add_shader {
                                    self.displays[0].add_shader(id);
                                }
                            });
                    }
                    ui.separator();
                }
                if ui
                    .add_enabled(
                        self.emu.is_initialized(),
                        egui::Button::new("Enter fullscreen"),
                    )
                    .clicked()
                {
                    self.enter_fullscreen(ctx);
                }
                if ui
                    .add_enabled(
                        self.emu.is_initialized(),
                        egui::Button::new("Enter Zen mode"),
                    )
                    .clicked()
                {
                    self.enter_zen_mode();
                }
                ui.separator();
                ui.checkbox(&mut self.workspace.log_open, "Log");
                ui.checkbox(&mut self.workspace.disassembly_open, "Disassembly");
                ui.checkbox(
                    &mut self.workspace.disassembly_labels,
                    "Show labels in disassembly",
                );
                ui.checkbox(
                    &mut self.workspace.disassembly_physical,
                    "Physical addresses in disassembly",
                );
                ui.checkbox(
                    &mut self.workspace.instruction_history_open,
                    "Instruction history",
                );
                ui.checkbox(
                    &mut self.workspace.systrap_history_open,
                    "System trap history",
                );
                ui.checkbox(&mut self.workspace.registers_open, "Registers");
                ui.checkbox(&mut self.workspace.breakpoints_open, "Breakpoints");
                ui.checkbox(&mut self.workspace.memory_open, "Memory");
                ui.checkbox(&mut self.workspace.watchpoints_open, "Watchpoints");
                ui.checkbox(&mut self.workspace.peripheral_debug_open, "Peripherals");
                ui.separator();
                if ui.button("Reset layout").clicked() {
                    self.workspace.reset_windows();
                    self.load_windows = true;
                }
            });
            ui.menu_button("Help", |ui| {
                ui.set_min_width(Self::SUBMENU_WIDTH);

                if ui.button("Documentation...").clicked() {
                    ctx.open_url(egui::OpenUrl::new_tab("https://docs.snowemu.com/"));
                }
                if ui.button("Website...").clicked() {
                    ctx.open_url(egui::OpenUrl::new_tab("https://snowemu.com/"));
                }
                ui.separator();
                if ui.button("Report an issue...").clicked() {
                    ctx.open_url(egui::OpenUrl::new_tab(
                        "https://github.com/twvd/snow/issues/new/choose",
                    ));
                }
                ui.separator();
                if ui.button("About Snow").clicked() {
                    self.about_dialog.open();
                }
            });
        });
    }

    /// The host's DNS server, looked up again at most every 5 seconds: the Ethernet menus that
    /// show it are drawn on every frame
    #[cfg(feature = "ethernet_nat")]
    fn host_dns(&mut self) -> Option<std::net::IpAddr> {
        let now = std::time::Instant::now();
        if self
            .host_dns
            .0
            .is_none_or(|at| now.duration_since(at) > std::time::Duration::from_secs(5))
        {
            self.host_dns = (Some(now), snow_core::net::host_dns_server());
        }
        self.host_dns.1
    }

    /// The network of the NAT gateway: the workspace's, else the default of the settings, else
    /// 10.0.0.1/8
    fn nat_config(&self) -> snow_core::devices::NatConfig {
        self.workspace
            .nat_network
            .or(self.settings.nat_network)
            .unwrap_or_default()
    }

    /// The items of the Devices menu for an Ethernet adapter, whatever its bus: its link and
    /// a packet capture
    #[cfg(feature = "ethernet")]
    fn draw_ethernet_items(
        &mut self,
        ui: &mut egui::Ui,
        bus: &str,
        slot: &str,
        target: &snow_core::devices::EthernetStatus,
    ) {
        use snow_core::devices::EthernetLinkType;

        ui.strong("Link type");

        let link_type = target.link.clone();
        let mut new_link_type = link_type.clone();
        ui.radio_value(&mut new_link_type, EthernetLinkType::Down, "Down");
        #[cfg(feature = "ethernet_nat")]
        {
            ui.radio_value(&mut new_link_type, EthernetLinkType::NAT, "NAT");
        }
        #[cfg(feature = "ethernet_nat_https_stripping")]
        {
            ui.radio_value(
                &mut new_link_type,
                EthernetLinkType::NATHttpsStripping,
                "NAT (HTTPS stripping)",
            );
        }
        #[cfg(feature = "ethernet_raw")]
        {
            for interface in pnet::datalink::interfaces()
                .into_iter()
                .filter(|i| i.is_up() && !i.ips.is_empty() && !i.is_loopback())
            {
                ui.radio_value(
                    &mut new_link_type,
                    EthernetLinkType::Bridge(interface.index),
                    format!("Bridge: {}", interface.name),
                );
            }
        }
        #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
        {
            let tap_devices: Vec<_> = pnet::datalink::interfaces()
                .into_iter()
                .filter(|i| i.name.starts_with("tap") || i.name.starts_with("snow"))
                .collect();

            if tap_devices.is_empty() {
                ui.weak("TAP devices: No TAP devices found");
            } else {
                for interface in tap_devices {
                    ui.radio_value(
                        &mut new_link_type,
                        EthernetLinkType::TapBridge(interface.name.clone()),
                        format!("TAP device: {}", interface.name),
                    );
                }
            }
        }

        if new_link_type != link_type {
            self.emu.set_eth_link(bus, slot, new_link_type);
        }

        #[cfg(feature = "ethernet_nat")]
        {
            ui.separator();
            ui.strong("NAT gateway");
            let nat = self.nat_config();
            let dns = match nat.dns.or_else(|| self.host_dns()) {
                Some(dns) => format!("DNS {}", dns),
                None => "no DNS server".to_string(),
            };
            ui.weak(format!(
                "{}/{} \u{b7} {}{}",
                std::net::Ipv4Addr::from(nat.gateway),
                nat.prefix_len,
                dns,
                if nat.host_at_gateway {
                    " \u{b7} host's localhost"
                } else {
                    ""
                }
            ));
            if ui.button("Settings...").clicked() {
                self.nat_dialog.open(nat);
                ui.close_kind(egui::UiKind::Menu);
            }
        }

        ui.separator();
        ui.strong("Packet capture");

        let capture_active = target.capture.as_ref().map(|s| s.active).unwrap_or(false);

        if capture_active {
            // Show capture information
            if let Some(capture) = &target.capture {
                ui.label(format!(
                    "Capturing to: {}",
                    capture
                        .filename
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("(unknown)")
                ));
                ui.label(format!("Packets: {}", capture.packet_count));

                if let Some(error) = &capture.error {
                    ui.colored_label(egui::Color32::RED, format!("Error: {}", error));
                }
            }

            if ui.button("Stop capture").clicked() {
                self.emu.stop_ethernet_capture(bus, slot);
                ui.close_kind(egui::UiKind::Menu);
            }
        } else if ui.button("Start capture...").clicked() {
            self.pcap_capture_dialog_target = (bus.to_string(), slot.to_string());
            self.pcap_capture_dialog
                .save_file(self.settings.native_file_dialogs);
            ui.close_kind(egui::UiKind::Menu);
        }
    }

    /// The items of the Devices menu for a hard disk, whatever its bus. A disk whose device
    /// model is `fixed` can't be removed while the machine runs: it takes another image, or its
    /// image is detached. The others are detached. Either is branched off to a copy of its
    /// image.
    fn draw_hard_disk_items(
        &mut self,
        ui: &mut egui::Ui,
        bus: &str,
        slot: &str,
        disk: &snow_core::devices::HardDiskStatus,
        fixed: bool,
    ) {
        if fixed {
            if ui.button("New image...").clicked() {
                self.create_disk_dialog.open(
                    bus,
                    slot,
                    format!("{} #{}", bus, slot),
                    None,
                    &self.workspace_dir(),
                );
            }
            let item = if disk.media.is_some() {
                "Change image..."
            } else {
                "Load image..."
            };
            if ui.button(item).clicked() {
                self.hdd_dialog_target = (bus.to_string(), slot.to_string());
                self.hdd_dialog.pick_file(self.settings.native_file_dialogs);
            }
            if ui
                .add_enabled(disk.media.is_some(), egui::Button::new("Detach image"))
                .clicked()
            {
                self.emu.force_eject(bus, slot);
            }
        } else if ui.button("Detach hard drive").clicked() {
            self.emu.remove_device(bus, slot);
        }
        ui.separator();
        if ui
            .add_enabled(
                !fixed || disk.media.is_some(),
                egui::Button::new("Branch off image..."),
            )
            .clicked()
        {
            self.hdd_dialog_target = (bus.to_string(), slot.to_string());
            self.hdd_dialog.save_file(self.settings.native_file_dialogs);
        }
        if let Some(scsi_name) = &disk.scsi_name {
            ui.separator();
            if ui.button("Advanced options...").clicked() {
                self.disk_options_dialog
                    .open(bus, slot, format!("{} #{}", bus, slot), scsi_name);
            }
        }
    }

    /// The devices of the other buses than the floppy buses and SCSI: one section per function,
    /// in the order of `FunctionInfo`, and by bus within a function. A section is drawn only
    /// when it has a device.
    fn draw_menu_other_devices(&mut self, ui: &mut egui::Ui) {
        let devices = self.emu.other_devices();
        let disks: Vec<_> = devices
            .iter()
            .filter(|d| matches!(d.status, FunctionStatus::HardDisk(_)))
            .collect();
        let empty = self.emu.empty_hard_disk_slots();
        if !disks.is_empty() || !empty.is_empty() {
            ui.separator();
            ui.strong("Hard disks");
            for device in disks {
                let FunctionStatus::HardDisk(disk) = &device.status else {
                    continue;
                };
                let image = disk
                    .media
                    .as_deref()
                    .and_then(Path::file_name)
                    .map_or_else(|| "(no image)".into(), |name| name.to_string_lossy());
                let fixed = device.device.model.info().fixed;
                ui.menu_button(
                    format!(
                        "{} {}: {}",
                        egui_material_icons::icons::ICON_HARD_DRIVE_2,
                        device.label,
                        image
                    ),
                    |ui| {
                        ui.set_min_width(Self::SUBMENU_WIDTH);
                        self.draw_hard_disk_items(ui, &device.bus, &device.slot, disk, fixed);
                        // A disk of the Lisa reports at most what the Office System takes
                        if let FunctionConfig::HardDisk(config) = &device.device.function
                            && matches!(
                                device.device.model,
                                DeviceModel::ProFile | DeviceModel::Widget
                            )
                        {
                            ui.separator();
                            let mut limited = !config.full_size;
                            if lisa_disk_limit_checkbox(ui, &mut limited).changed() {
                                self.emu.set_hard_disk_full_size(
                                    &device.bus,
                                    &device.slot,
                                    !limited,
                                );
                            }
                        }
                    },
                );
            }
            for (bus, slot, info) in &empty {
                let label = self.emu.slot_label(bus, slot);
                ui.menu_button(
                    format!(
                        "{} {}: (no device)",
                        egui_material_icons::icons::ICON_BLOCK,
                        label
                    ),
                    |ui| {
                        ui.set_min_width(Self::SUBMENU_WIDTH + 50.0);
                        let lisa = bus == bus_id::LISA_PARALLEL;
                        if lisa {
                            lisa_disk_limit_checkbox(ui, &mut self.lisa_disk_limit_default);
                            ui.separator();
                        }
                        if ui
                            .button(format!("Create new {} image...", info.name))
                            .clicked()
                        {
                            self.create_disk_dialog.open(
                                bus,
                                slot,
                                label.clone(),
                                lisa.then_some(self.lisa_disk_limit_default),
                                &self.workspace_dir(),
                            );
                        }
                        if ui.button(format!("Load {} image...", info.name)).clicked() {
                            self.lisa_disk_dialog_limit = self.lisa_disk_limit_default;
                            self.hdd_dialog_target = (bus.clone(), slot.clone());
                            self.hdd_dialog.pick_file(self.settings.native_file_dialogs);
                        }
                    },
                );
            }
        }
        #[cfg(feature = "ethernet")]
        {
            let adapters: Vec<_> = devices
                .iter()
                .filter(|d| matches!(d.status, FunctionStatus::Ethernet(_)))
                .collect();
            if !adapters.is_empty() {
                ui.separator();
                ui.strong("Ethernet");
                for device in adapters {
                    let FunctionStatus::Ethernet(adapter) = &device.status else {
                        continue;
                    };
                    ui.menu_button(
                        format!(
                            "{} {}",
                            egui_material_icons::icons::ICON_SETTINGS_ETHERNET,
                            device.label
                        ),
                        |ui| {
                            ui.set_min_width(Self::SUBMENU_WIDTH);
                            self.draw_ethernet_items(ui, &device.bus, &device.slot, adapter);
                        },
                    );
                }
            }
        }
    }

    fn draw_scsi_target_menu(&mut self, ui: &mut egui::Ui, slot: &ScsiSlot, show_detach: bool) {
        let id = slot.id;
        // One piece of menu per function
        if let Some(status) = &slot.status {
            match status {
                FunctionStatus::HardDisk(disk) => {
                    ui.menu_button(
                        format!(
                            "{} SCSI #{}: HDD {} ({:0.2}MB)",
                            egui_material_icons::icons::ICON_HARD_DRIVE_2,
                            id,
                            disk.media
                                .as_deref()
                                .and_then(Path::file_name)
                                .unwrap_or_default()
                                .to_string_lossy(),
                            disk.capacity / 1024 / 1024
                        ),
                        |ui| {
                            ui.set_min_width(Self::SUBMENU_WIDTH);
                            let fixed = slot.device.as_ref().is_some_and(|d| d.model.info().fixed);
                            self.draw_hard_disk_items(
                                ui,
                                bus_id::SCSI,
                                &id.to_string(),
                                disk,
                                fixed,
                            );
                        },
                    );
                }
                FunctionStatus::Cdrom(target) => {
                    if let Some(image) = target.image.as_ref() {
                        // CD inserted
                        ui.menu_button(
                            format!(
                                "{} SCSI #{}: CD {}",
                                egui_material_icons::icons::ICON_ALBUM,
                                id,
                                image.file_name().unwrap_or_default().to_string_lossy(),
                            ),
                            |ui| {
                                ui.set_min_width(Self::SUBMENU_WIDTH);
                                if let Some(folder) = target.folder.as_ref() {
                                    ui.weak(format!(
                                        "Toolbox managed folder:\n{}",
                                        folder.display()
                                    ));
                                    ui.weak("Guest swaps discs via the BlueSCSI Toolbox");
                                    ui.separator();
                                }
                                if show_detach {
                                    if ui.button("Detach CD-ROM drive").clicked() {
                                        self.emu.scsi_detach_target(id);
                                    }
                                } else {
                                    ui.disable();
                                    let _ = ui.button("No actions");
                                }
                            },
                        );
                    } else {
                        ui.menu_button(
                            format!(
                                "{} SCSI #{}: CD (no media)",
                                egui_material_icons::icons::ICON_EJECT,
                                id,
                            ),
                            |ui| {
                                ui.set_min_width(Self::SUBMENU_WIDTH);
                                if let Some(folder) = target.folder.as_ref() {
                                    ui.weak(format!(
                                        "Toolbox managed folder:\n{}",
                                        folder.display()
                                    ));
                                    ui.separator();
                                }
                                if ui.button("Load image...").clicked() {
                                    self.cdrom_dialog_idx = id;
                                    self.cdrom_dialog
                                        .pick_file(self.settings.native_file_dialogs);
                                }
                                ui.menu_button("Load recent image", |ui| {
                                    ui.set_min_width(Self::SUBMENU_WIDTH);
                                    for (idx, path, display_name) in
                                        self.settings.get_recent_cd_images_for_display()
                                    {
                                        if ui.button(format!("{}: {}", idx, display_name)).clicked()
                                        {
                                            self.emu.scsi_load_cdrom(id, &path);
                                            self.settings.add_recent_cd_image(&path);
                                        }
                                    }
                                    if self.settings.recent_cd_images.is_empty() {
                                        ui.weak("No recent images");
                                    }
                                });
                                if ui.button("Mount image from files...").clicked() {
                                    self.cdrom_dialog_idx = id;
                                    self.cdrom_files_dialog
                                        .pick_multiple(self.settings.native_file_dialogs);
                                }
                                if ui
                                    .button("Attach Toolbox managed folder...")
                                    .on_hover_text(
                                        "Replace this drive with a folder of CD images the \
                                         guest can swap between using the BlueSCSI Toolbox",
                                    )
                                    .clicked()
                                {
                                    self.cdrom_dialog_idx = id;
                                    self.cdrom_folder_dialog
                                        .pick_directory(self.settings.native_file_dialogs);
                                }
                                if let Some(physical_drives) = snow_core::mac::scsi::cdrom::backends::query_physical_cdrom_drives() {
                                    ui.menu_button("Mount physical CD-ROM drive", |ui| {
                                        ui.set_min_width(Self::SUBMENU_WIDTH);
                                        for drive in &physical_drives {
                                            if ui.button(&drive.friendly_name).clicked() {
                                                log::info!("Mounting drive at path {}", drive.path.to_str().unwrap());
                                                self.emu.scsi_load_cdrom(id, &drive.path);
                                            }
                                        }
                                        if physical_drives.is_empty() {
                                            ui.weak("No physical CD-ROM drives available");
                                        }
                                    });
                                }
                                if show_detach {
                                    ui.separator();
                                    if ui.button("Detach CD-ROM drive").clicked() {
                                        self.emu.scsi_detach_target(id);
                                    }
                                }
                            },
                        );
                    }
                }
                #[cfg(feature = "ethernet")]
                FunctionStatus::Ethernet(target) => {
                    ui.menu_button(
                        format!(
                            "{} SCSI #{}: {}",
                            egui_material_icons::icons::ICON_SETTINGS_ETHERNET,
                            id,
                            slot.name(),
                        ),
                        |ui| {
                            ui.set_min_width(Self::SUBMENU_WIDTH);
                            self.draw_ethernet_items(ui, bus_id::SCSI, &id.to_string(), target);

                            ui.separator();
                            if ui.button("Detach").clicked() {
                                self.emu.scsi_detach_target(id);
                            }
                        },
                    );
                }
                #[cfg(feature = "printer")]
                FunctionStatus::Printer(_) => {
                    ui.menu_button(
                        format!(
                            "{} SCSI #{}: {}",
                            egui_material_icons::icons::ICON_PRINT,
                            id,
                            slot.name(),
                        ),
                        |ui| {
                            ui.set_min_width(Self::SUBMENU_WIDTH);
                            ui.label("Status: Online"); // placeholder
                            ui.separator();
                            if ui.button("Detach").clicked() {
                                self.emu.scsi_detach_target(id);
                            }
                        },
                    );
                }
                // The functions of the devices this build doesn't have
                #[cfg(not(feature = "ethernet"))]
                FunctionStatus::Ethernet(_) => (),
                #[cfg(not(feature = "printer"))]
                FunctionStatus::Printer(_) => (),
                // Not the functions of a SCSI device
                FunctionStatus::Floppy(_)
                | FunctionStatus::Display(_)
                | FunctionStatus::AppleIIeCard
                | FunctionStatus::GenericAdapter => (),
            }
        } else {
            ui.menu_button(
                format!(
                    "{} SCSI #{}: (no device)",
                    egui_material_icons::icons::ICON_BLOCK,
                    id
                ),
                |ui| {
                    ui.set_min_width(Self::SUBMENU_WIDTH + 50.0);
                    if ui.button("Create new HDD image...").clicked() {
                        self.create_disk_dialog.open(
                            bus_id::SCSI,
                            &id.to_string(),
                            format!("SCSI ID #{}", id),
                            None,
                            &self.workspace_dir(),
                        );
                    }
                    if ui.button("Load HDD disk image...").clicked() {
                        self.hdd_dialog_target = (bus_id::SCSI.to_string(), id.to_string());
                        self.hdd_dialog.pick_file(self.settings.native_file_dialogs);
                    }
                    ui.separator();
                    if ui.button("Attach CD-ROM drive (with image)...").clicked() {
                        self.cdrom_dialog_idx = id;
                        self.cdrom_dialog
                            .pick_file(self.settings.native_file_dialogs);
                    }
                    if ui.button("Attach CD-ROM drive (empty)").clicked() {
                        self.emu.scsi_attach_cdrom(id);
                    }
                    if ui
                        .button("Attach CD-ROM drive (Toolbox managed Folder)...")
                        .on_hover_text(
                            "Attach a folder of CD images the guest can swap between \
                             using the BlueSCSI Toolbox",
                        )
                        .clicked()
                    {
                        self.cdrom_dialog_idx = id;
                        self.cdrom_folder_dialog
                            .pick_directory(self.settings.native_file_dialogs);
                    }
                    #[cfg(feature = "ethernet")]
                    {
                        ui.separator();
                        if ui
                            .add_enabled(
                                !self.emu.scsi_slots().is_some_and(|slots| {
                                    slots.iter().any(|slot| {
                                        matches!(slot.status, Some(FunctionStatus::Ethernet(_)))
                                    })
                                }),
                                egui::Button::new("Attach Ethernet controller"),
                            )
                            .clicked()
                        {
                            self.emu.scsi_attach_ethernet(id);
                        }
                    }
                    #[cfg(feature = "printer")]
                    {
                        if ui
                            .add_enabled(
                                !self.emu.scsi_slots().is_some_and(|slots| {
                                    slots.iter().any(|slot| {
                                        matches!(slot.status, Some(FunctionStatus::Printer(_)))
                                    })
                                }),
                                egui::Button::new("Attach LaserWriter IISC printer"),
                            )
                            .clicked()
                        {
                            self.emu.scsi_attach_printer(id);
                        }
                    }
                },
            );
        }
    }

    fn draw_serial_bridge_menu(&mut self, ui: &mut egui::Ui, ch: SccCh) {
        let is_enabled = self.emu.is_serial_bridge_enabled(ch);
        let emu_ready = self.emu.is_initialized();

        if is_enabled {
            // Bridge is active - show status and disable option
            if let Some(status) = self.emu.get_serial_bridge_status(ch) {
                ui.label(format!("Bridge: {}", status));
            }
            if ui
                .add_enabled(emu_ready, egui::Button::new("Disable bridge"))
                .clicked()
            {
                let _ = self.emu.disable_serial_bridge(ch);
                self.workspace.serial_bridges[ch as usize] = None;
            }
        } else {
            // Bridge is inactive - show enable options
            ui.strong("Serial Bridge");

            #[cfg(unix)]
            if ui
                .add_enabled(emu_ready, egui::Button::new("Enable PTY bridge"))
                .clicked()
            {
                let _ = self.emu.enable_serial_bridge(ch, SerialBridgeConfig::Pty);
                self.workspace.serial_bridges[ch as usize] = Some(SerialBridgeConfig::Pty);
            }

            let port = match ch {
                SccCh::A => 1984,
                SccCh::B => 1985,
            };
            if ui
                .add_enabled(
                    emu_ready,
                    egui::Button::new(format!("Enable TCP bridge (port {})", port)),
                )
                .clicked()
            {
                let _ = self
                    .emu
                    .enable_serial_bridge(ch, SerialBridgeConfig::Tcp(port));
                self.workspace.serial_bridges[ch as usize] = Some(SerialBridgeConfig::Tcp(port));
            }

            if ui
                .add_enabled(emu_ready, egui::Button::new("Enable LocalTalk (UDP)"))
                .clicked()
            {
                let _ = self
                    .emu
                    .enable_serial_bridge(ch, SerialBridgeConfig::LocalTalk);
                self.workspace.serial_bridges[ch as usize] = Some(SerialBridgeConfig::LocalTalk);
            }
        }
    }

    #[cfg(feature = "afp_server")]
    fn draw_afp_menu(&mut self, ui: &mut egui::Ui) {
        let active = matches!(
            &self.workspace.serial_bridges[1],
            Some(SerialBridgeConfig::AppleTalk { .. })
        );
        let mut enabled = active;
        let have_folder = self.workspace.get_afp_shared_dir().is_some();
        // A folder is required: the server never silently shares a
        // /var/tmp path (which would not even make sense on Windows)
        ui.add_enabled_ui(have_folder || active, |ui| {
            ui.checkbox(&mut enabled, "Enable AppleShare file server");
        });
        if !have_folder && !active {
            ui.small("Choose a shared folder first.");
        }
        if enabled != active {
            if enabled {
                self.afp_replaced_bridge = self.workspace.serial_bridges[1].take();
                self.apply_afp_bridge();
            } else {
                // The server uses the printer port: whatever bridge it
                // replaced comes back
                self.workspace.serial_bridges[1] = self.afp_replaced_bridge.take();
                match &self.workspace.serial_bridges[1] {
                    Some(config) => {
                        let _ = self.emu.enable_serial_bridge(SccCh::B, config.clone());
                    }
                    None => {
                        let _ = self.emu.disable_serial_bridge(SccCh::B);
                    }
                }
            }
        }
        if !active && self.workspace.serial_bridges[1].is_some() {
            ui.small("The server uses the printer port, in place of its bridge.");
        }
        // The desktop database's scan progress, live from the bridge
        if enabled
            && let Some(snow_core::mac::serial_bridge::SerialBridgeStatus::LocalTalk(status)) =
                self.emu.get_serial_bridge_status(SccCh::B)
        {
            if !status.scan_done {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!(
                        "Desktop database: {} entries scanned",
                        status.scan_entries
                    ));
                });
            } else if status.scan_apps > 0 {
                ui.label(format!(
                    "Desktop database: {} apps, {} icons",
                    status.scan_apps, status.scan_icons
                ));
            }
        }

        // The shared folder and the volume name can be chosen before
        // enabling; they are applied to the running server when it is
        // enabled (or re-applied when it is already running)
        ui.label("Shared folder:");
        let mut dir_str = self
            .workspace
            .get_afp_shared_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        ui.add_enabled(false, egui::TextEdit::singleline(&mut dir_str));
        if ui.button("Select folder...").clicked() {
            self.afp_dir_dialog
                .pick_directory(self.settings.native_file_dialogs);
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Volume name:");
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.workspace.afp_volume_name)
                    .desired_width(140.0)
                    // AFP volume names are at most 27 characters
                    .char_limit(27),
            );
            // What cannot be a volume name on the wire never gets in
            self.workspace
                .afp_volume_name
                .retain(snow_core::mac::serial_bridge::afp_volume_name_char_ok);
            // The bridge is rebuilt on focus loss and only when the
            // name really changed — not on every keystroke (a rebuild
            // restarts the scan and drops the guest's session)
            let built_name = match &self.workspace.serial_bridges[1] {
                Some(SerialBridgeConfig::AppleTalk { volume_name, .. }) => {
                    volume_name.clone().unwrap_or_default()
                }
                _ => String::new(),
            };
            if response.lost_focus() && self.workspace.afp_volume_name != built_name && enabled {
                self.apply_afp_bridge();
            }
        });
        // A nested menu, because a ComboBox popup would close the
        // enclosing menu
        let version_before = self.workspace.afp_max_version;
        ui.menu_button(
            format!("Maximum AFP version: {}", self.workspace.afp_max_version),
            |ui| {
                use snow_core::mac::serial_bridge::AfpMaxVersion::*;
                ui.selectable_value(
                    &mut self.workspace.afp_max_version,
                    Max22,
                    Max22.to_string(),
                );
                ui.selectable_value(
                    &mut self.workspace.afp_max_version,
                    Max21,
                    Max21.to_string(),
                );
                ui.selectable_value(
                    &mut self.workspace.afp_max_version,
                    Max20,
                    Max20.to_string(),
                );
                ui.selectable_value(
                    &mut self.workspace.afp_max_version,
                    Max11,
                    Max11.to_string(),
                );
            },
        );
        if self.workspace.afp_max_version != version_before && enabled {
            self.apply_afp_bridge();
        }
        let read_only_before = self.workspace.afp_settings.read_only;
        ui.checkbox(&mut self.workspace.afp_settings.read_only, "Read only");
        if self.workspace.afp_settings.read_only {
            ui.small("Files can be copied off the volume, not onto it.");
        } else {
            ui.colored_label(
                egui::Color32::YELLOW,
                "Writes will create .AppleDouble metadata folders in the shared directory.",
            );
        }
        if self.workspace.afp_settings.read_only != read_only_before && enabled {
            self.apply_afp_bridge();
        }

        // The advanced settings live in their own dialog
        if ui.button("Advanced…").clicked() {
            self.afp_advanced_snapshot = self.workspace.afp_settings;
            self.afp_advanced_open = true;
        }
        if enabled {
            ui.separator();
            ui.label("In the guest, make AppleTalk active on the printer port");
            ui.label("and use the Chooser to mount the volume.");
        } else if !have_folder {
            ui.label("Choose a shared folder, then enable the server above.");
        }
    }

    /// The file server's bridge configuration, built from the workspace's
    /// settings, the one place they are kept: None until a folder is
    /// chosen
    #[cfg(feature = "afp_server")]
    fn afp_bridge_config(&self) -> Option<SerialBridgeConfig> {
        Some(SerialBridgeConfig::AppleTalk {
            root: self.workspace.get_afp_shared_dir()?,
            volume_name: Some(self.workspace.afp_volume_name.clone()),
            max_version: self.workspace.afp_max_version,
            settings: self.workspace.afp_settings,
        })
    }

    /// Build the AppleTalk bridge configuration from the workspace
    /// settings and apply it to SCC channel B (the printer port)
    #[cfg(feature = "afp_server")]
    fn apply_afp_bridge(&mut self) {
        let Some(config) = self.afp_bridge_config() else {
            return;
        };
        self.workspace.serial_bridges[1] = Some(config.clone());
        if self.emu.is_initialized() {
            let _ = self.emu.enable_serial_bridge(SccCh::B, config);
        }
    }

    fn draw_menu_floppies(&mut self, ui: &mut egui::Ui) {
        let drives = self.emu.floppy_slots();
        // The image files of which a disk has writes that aren't saved: in a drive, or kept. Their
        // links are followed, as in the recent images.
        let unsaved: Vec<PathBuf> = drives
            .iter()
            .filter(|drive| drive.status.dirty)
            .filter_map(|drive| drive.status.image.as_deref())
            .chain(
                self.emu
                    .kept_floppies()
                    .iter()
                    .filter_map(|kept| kept.path.as_deref()),
            )
            .map(follow_links)
            .collect();
        for (i, drive) in drives.iter().enumerate() {
            let (bus, slot, d) = (drive.bus.as_str(), drive.slot.as_str(), &drive.status);
            // The drives of another bus, such as those of the Apple IIe Card, are apart
            if i > 0 && drives[i - 1].bus != drive.bus {
                ui.separator();
            }
            ui.menu_button(
                format!(
                    "{} {}: {}{}",
                    if d.ejected {
                        egui_material_icons::icons::ICON_EJECT
                    } else if d.writeback_enabled {
                        egui_material_icons::icons::ICON_AUTORENEW
                    } else if d.dirty {
                        egui_material_icons::icons::ICON_SAVE_AS
                    } else {
                        egui_material_icons::icons::ICON_SAVE
                    },
                    drive.label,
                    if d.ejected { "(ejected)" } else { &d.title },
                    // A pencil marks a disk with writes that aren't saved
                    Self::format_unsaved_mark(!d.ejected && d.dirty),
                ),
                |ui| {
                    ui.set_min_width(Self::SUBMENU_WIDTH);
                    // What a drive can't do now is greyed; what it can never do isn't drawn
                    if !drive.info.blank_formats.is_empty() {
                        // The sizes the drive takes
                        ui.menu_button("Insert blank floppy", |ui| {
                            for &format in drive.info.blank_formats {
                                if ui
                                    .button(Self::format_blank_size(&drive.info, format))
                                    .clicked()
                                {
                                    self.emu.insert_blank_floppy(bus, slot, format);
                                }
                            }
                        });
                        ui.separator();
                    }
                    if ui.button("Load image...").clicked() {
                        self.pick_floppy_image(bus, slot, &drive.info);
                    }
                    ui.menu_button("Load recent image", |ui| {
                        ui.set_min_width(Self::SUBMENU_WIDTH);
                        // The disks kept for their writes come first, in a drive that writes
                        let kept = if drive.info.writable {
                            self.emu.kept_floppies().to_vec()
                        } else {
                            vec![]
                        };
                        for kept in &kept {
                            self.draw_menu_kept_floppy(ui, bus, slot, drive.info.images, kept);
                        }
                        if !kept.is_empty() {
                            ui.separator();
                        }
                        let recent = self
                            .settings
                            .get_recent_floppy_images_for_display(drive.info.images);
                        for (idx, path, display_name) in &recent {
                            let mark =
                                Self::format_unsaved_mark(unsaved.contains(&follow_links(path)));
                            if ui
                                .button(format!("{}: {}{}", idx, display_name, mark))
                                .clicked()
                            {
                                // A drive that never writes always mounts write-protected
                                let wp = self.floppy_wp_default || !drive.info.writable;
                                self.request_load_floppy(
                                    bus,
                                    slot,
                                    path,
                                    drive.info.images,
                                    wp,
                                    WritebackRequest::Settings,
                                );
                            }
                        }
                        if recent.is_empty() {
                            ui.weak("No recent images");
                        }
                        if !kept.is_empty() {
                            ui.separator();
                            if ui.button("Forget all writes").clicked() {
                                self.emu.forget_all_kept_floppies();
                            }
                        }
                    });
                    // A drive that never writes has no disk to put back or save
                    if drive.info.writable
                        && ui
                            .add_enabled(
                                d.last_ejected.is_some(),
                                egui::Button::new("Re-insert last ejected floppy"),
                            )
                            .clicked()
                    {
                        self.emu.reload_floppy(bus, slot);
                    }
                    if drive.info.writable {
                        ui.checkbox(&mut self.floppy_wp_default, "Mount write-protected")
                            .on_hover_text(
                                "Floppy images are mounted write-protected. The file \
                                 dialog starts with write-protect checked.",
                            );
                        let mut wb = d.writeback_enabled;
                        let resp = ui.add_enabled(
                            d.writeback_supported,
                            egui::Checkbox::new(&mut wb, "Auto-save changes (writeback)"),
                        );
                        if d.writeback_supported {
                            resp.on_hover_text(
                                "When enabled, the image is written back to its source file.",
                            );
                        } else {
                            resp.on_disabled_hover_text(
                                "Needs a floppy that isn't write-protected, from a MOOF, DiskCopy \
                                 4.2, raw or 2IMG file",
                            );
                        }
                        if wb != d.writeback_enabled {
                            self.emu.set_floppy_writeback(bus, slot, wb);
                        }
                        // With writeback off, the writes go to the file when the user asks
                        if ui
                            .add_enabled(
                                d.dirty && d.writeback_supported,
                                egui::Button::new("Write changes to the file"),
                            )
                            .clicked()
                        {
                            self.emu.write_floppy(bus, slot);
                        }
                        ui.separator();
                        // The dialog remembers the disk, which may leave the drive meanwhile.
                        // The disk then tracks the new file.
                        if ui
                            .add_enabled(d.disk.is_some(), egui::Button::new("Save as..."))
                            .clicked()
                            && let Some(id) = d.disk
                        {
                            self.save_floppy_image(FloppyDialogTarget::SaveAs(id));
                        }
                        // The disk keeps its file. A disk with no file has nothing to copy apart
                        // from: "Save as..." gives it one.
                        if ui
                            .add_enabled(d.image.is_some(), egui::Button::new("Save a copy as..."))
                            .clicked()
                            && let Some(id) = d.disk
                        {
                            self.save_floppy_image(FloppyDialogTarget::SaveCopy(id));
                        }
                        if ui
                            .add_enabled(
                                d.last_ejected.is_some(),
                                egui::Button::new("Save last ejected image..."),
                            )
                            .clicked()
                            && let Some(id) = d.last_ejected
                        {
                            self.save_floppy_image(FloppyDialogTarget::SaveCopy(id));
                        }
                    }
                    ui.separator();

                    if ui
                        .add_enabled(
                            !d.ejected,
                            egui::Button::new(if drive.info.guest_ejects {
                                "Force eject"
                            } else {
                                "Eject"
                            }),
                        )
                        .clicked()
                    {
                        self.emu.force_eject(bus, slot);
                    }

                    if drive.info.rpm_control {
                        ui.separator();
                        ui.label("Simulate drive RPM variance");
                        let adjustment = self
                            .floppy_rpm_adjustment
                            .entry((bus.to_string(), slot.to_string()))
                            .or_default();
                        if ui
                            .add(egui::Slider::new(adjustment, -100..=100).suffix(" RPM"))
                            .changed()
                        {
                            self.emu.set_floppy_rpm_adjustment(bus, slot, *adjustment);
                        }
                    }
                },
            );
        }
    }

    fn draw_fast_forward_button(&self, ui: &mut egui::Ui) -> egui::Response {
        let is_active = self.ff_on;
        let selection_color = ui.visuals().selection.stroke.color;
        let icon = egui_material_icons::icons::ICON_FAST_FORWARD;
        let mut text = egui::RichText::new(icon);
        if is_active {
            text = text.color(selection_color);
        }

        let response = ui
            .add_enabled(self.emu.is_running(), egui::Button::new(text))
            .on_hover_text("Fast-forward execution");

        if is_active {
            let font_id = egui::FontId::proportional(9.0);
            let badge_text = egui::WidgetText::from(
                egui::RichText::new(self.emu.effective_speed_label()).font(font_id),
            );
            let galley = badge_text.into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::MAX,
                egui::FontSelection::Default,
            );
            let badge_pos = egui::pos2(
                response.rect.right() - galley.size().x - 1.0,
                response.rect.top() + 1.0,
            );
            ui.painter().galley(badge_pos, galley, selection_color);
        }

        response
    }

    fn draw_toolbar(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.style_mut().text_styles.insert(
                egui::TextStyle::Button,
                egui::FontId::new(24.0, eframe::epaint::FontFamily::Proportional),
            );

            if ui
                .add(egui::Button::new(egui_material_icons::icons::ICON_MEMORY))
                .on_hover_text("Load ROM...")
                .clicked()
            {
                self.open_model_dialog();
            }
            if self.emu.is_initialized() {
                ui.separator();
                if self.emu.get_model().is_some_and(MacModel::is_lisa)
                    && ui
                        .add(egui::Button::new(
                            egui_material_icons::icons::ICON_POWER_SETTINGS_NEW,
                        ))
                        .on_hover_text("On-off button")
                        .clicked()
                {
                    self.emu.lisa_on_off_button();
                }
                // The Power key's symbol on Apple's keyboards. Only the
                // monospace font has the hollow triangle.
                if self.emu.get_model().is_some_and(MacModel::has_adb) {
                    // egui gives up on a click held for long, but not on a drag
                    let button = ui
                        .add_enabled(
                            self.emu.is_running(),
                            egui::Button::new(
                                egui::RichText::new("◁").family(egui::FontFamily::Monospace),
                            )
                            .sense(egui::Sense::click_and_drag()),
                        )
                        .on_hover_text("Power key");
                    let down = button.is_pointer_button_down_on();
                    if down != self.power_key_down {
                        self.power_key_down = down;
                        self.emu.update_power_key(down);
                    } else if button.clicked() {
                        // Pressed and released within a frame
                        self.emu.power_key();
                    }
                }
                if ui
                    .add(egui::Button::new(
                        egui_material_icons::icons::ICON_RESTART_ALT,
                    ))
                    .on_hover_text("Reset machine")
                    .clicked()
                {
                    self.emu.reset();
                    if self.settings.run_on_reset {
                        self.emu.run();
                    }
                }

                if self.emu.is_running() {
                    if ui
                        .add(egui::Button::new(egui_material_icons::icons::ICON_PAUSE))
                        .on_hover_text("Pause execution")
                        .clicked()
                    {
                        self.emu.stop();
                    }
                } else if ui
                    .add(egui::Button::new(
                        egui_material_icons::icons::ICON_PLAY_ARROW,
                    ))
                    .on_hover_text("Resume execution")
                    .clicked()
                {
                    self.emu.run();
                }

                if self.draw_fast_forward_button(ui).clicked() {
                    self.toggle_ff();
                }

                if let Some(joy) = &mut self.iie_joystick
                    && joy.emulation()
                    && ui
                        .add(egui::Button::selectable(
                            joy.keys_on(),
                            egui_material_icons::icons::ICON_SPORTS_ESPORTS,
                        ))
                        .on_hover_text(joy.help())
                        .clicked()
                {
                    let on = !joy.keys_on();
                    joy.set_keys_on(on);
                }

                if ui
                    .add_enabled(
                        !self.emu.is_running(),
                        egui::Button::new(egui_material_icons::icons::ICON_STEP_INTO),
                    )
                    .on_hover_text("Step into")
                    .clicked()
                {
                    self.emu.step();
                }
                if ui
                    .add_enabled(
                        !self.emu.is_running(),
                        egui::Button::new(egui_material_icons::icons::ICON_STEP_OVER),
                    )
                    .on_hover_text("Step over")
                    .clicked()
                {
                    self.emu.step_over();
                }
                if ui
                    .add_enabled(
                        !self.emu.is_running(),
                        egui::Button::new(egui_material_icons::icons::ICON_STEP_OUT),
                    )
                    .on_hover_text("Step out")
                    .clicked()
                {
                    self.emu.step_out();
                }

                ui.separator();
                let audio_muted = self.emu.audio_is_muted();
                let _audio_underrun = self.emu.audio_is_underrun();
                // TODO: display clock graphic if audio is underrun?
                if ui
                    .add_enabled(
                        true,
                        egui::Button::new(if audio_muted {
                            egui_material_icons::icons::ICON_VOLUME_OFF
                        } else {
                            egui_material_icons::icons::ICON_VOLUME_UP
                        }),
                    )
                    .on_hover_text(if audio_muted {
                        "Unmute audio"
                    } else {
                        "Mute audio"
                    })
                    .on_disabled_hover_text(
                        "Audio has been disabled because the emulator is \
                                            paused or performance is insufficient",
                    )
                    .clicked()
                {
                    self.emu.audio_mute(!audio_muted);
                }
                ui.separator();
                if ui
                    .add(egui::Button::new(
                        egui_material_icons::icons::ICON_PHOTO_CAMERA,
                    ))
                    .on_hover_text("Take screenshot")
                    .clicked()
                {
                    self.screenshot();
                }
                if ui
                    .add(egui::Button::new(
                        egui_material_icons::icons::ICON_CONTENT_COPY,
                    ))
                    .on_hover_text("Copy emulator clipboard to host")
                    .clicked()
                {
                    self.copy_from_emulator();
                }
                if ui
                    .add_enabled(
                        self.emu.is_running() && self.type_clipboard_queue.is_empty(),
                        egui::Button::new(egui_material_icons::icons::ICON_CONTENT_PASTE),
                    )
                    .on_hover_text("Type host clipboard contents")
                    .clicked()
                {
                    self.type_clipboard();
                }
                ui.separator();
                if ui
                    .add(egui::Button::new(
                        egui_material_icons::icons::ICON_FULLSCREEN,
                    ))
                    .on_hover_text("Enter fullscreen")
                    .clicked()
                {
                    self.enter_fullscreen(ctx);
                }
                if ui
                    .add(egui::Button::new(
                        egui_material_icons::icons::ICON_FILTER_CENTER_FOCUS,
                    ))
                    .on_hover_text("Enter Zen mode")
                    .clicked()
                {
                    self.enter_zen_mode();
                }
            }
        });
    }

    fn default_dir() -> PathBuf {
        dirs::home_dir().unwrap_or_else(|| env::current_dir().unwrap())
    }

    fn workspace_dir(&self) -> PathBuf {
        self.workspace_file
            .clone()
            .map(|f| f.parent().unwrap().to_path_buf())
            .unwrap_or_else(Self::default_dir)
    }

    pub fn show_error(&mut self, text: &impl std::fmt::Display) {
        self.error_dialog_open = true;
        self.error_string = text.to_string();
    }

    /// What the picker of a kind of floppy image calls its files, its key in `floppy_dialogs`
    const fn floppy_images_label(images: FloppyImages) -> &'static str {
        match images {
            FloppyImages::Mac => "Floppy images",
            FloppyImages::Files { label, .. } => label,
        }
    }

    /// Formats the size of a blank disk for the menu of a drive: the guest formats a blank 800K
    /// disk as 400K or 800K, or as 720K in a SuperDrive.
    fn format_blank_size(info: &FloppyInfo, format: FloppyType) -> &'static str {
        match format {
            FloppyType::Mac400K => "400K",
            FloppyType::Mac800K if info.blank_formats.contains(&FloppyType::Mfm144M) => {
                "400K/720K/800K"
            }
            FloppyType::Mac800K => "400K/800K",
            FloppyType::Mfm144M => "1.44MB",
            FloppyType::Mfm720K => "720K",
            FloppyType::Twiggy => "Twiggy",
            FloppyType::Mfm288M => "2.88MB",
        }
    }

    /// The picker of a kind of floppy image, made the first time
    fn floppy_dialog(&mut self, images: FloppyImages) -> &mut SnowFileDialog {
        let label = Self::floppy_images_label(images);
        let storage = &self.settings.fd_floppy;
        self.floppy_dialogs.entry(label).or_insert_with(|| {
            let dialog = match images {
                FloppyImages::Mac => {
                    let mut dialog = SnowFileDialog::new()
                        .add_filter(label, &snow_floppy::loaders::ImageType::all_extensions());
                    // The extension of the file picks the format it is saved in
                    for (format, extension) in snow_floppy::files::SAVE_FORMATS {
                        dialog = dialog.add_save_extension(format.as_friendly_str(), extension);
                    }
                    dialog.default_save_extension(
                        snow_floppy::loaders::ImageType::MOOF.as_friendly_str(),
                    )
                }
                FloppyImages::Files { extensions, .. } => {
                    SnowFileDialog::new().add_filter(label, extensions)
                }
            };
            dialog
                .opening_mode(egui_file_dialog::OpeningMode::LastVisitedDir)
                .initial_directory(Self::default_dir())
                .storage(storage.clone())
        })
    }

    /// The write-protect checkbox of a floppy image picker, ticked and greyed when the image
    /// can only be mounted write-protected
    fn floppy_wp_checkbox(ui: &mut egui::Ui, wp: &mut bool, locked: bool) {
        if locked {
            ui.add_enabled(
                false,
                egui::Checkbox::new(&mut true, "Mount write-protected"),
            );
        } else {
            ui.checkbox(wp, "Mount write-protected");
        }
    }

    /// The writeback checkbox of a floppy image picker, beside write-protect: the image is
    /// loaded with writeback on, and Snow asks nothing more. Greyed and off when `possible` is
    /// false: the image is loaded write-protected, or Snow can't write it back.
    fn draw_floppy_wb_checkbox(ui: &mut egui::Ui, wb: &mut bool, possible: bool) {
        // Greyed, the box is off: the image goes in without writeback
        if !possible {
            *wb = false;
        }
        ui.add_enabled(possible, egui::Checkbox::new(wb, "Writeback"))
            .on_hover_text("The writes of the guest go back to the image file");
    }

    /// Opens the picker of the images a floppy drive takes, to load one into it
    fn pick_floppy_image(&mut self, bus: &str, slot: &str, info: &FloppyInfo) {
        self.floppy_dialog_target = FloppyDialogTarget::Load(bus.to_string(), slot.to_string());
        self.floppy_dialog_images = info.images;
        self.floppy_dialog_writable = info.writable;
        // A drive that never writes always mounts write-protected
        self.floppy_dialog_wp = self.floppy_wp_default || !info.writable;
        self.floppy_dialog_wb = false;
        self.floppy_dialog_wb_possible = None;
        let native = self.settings.native_file_dialogs;
        self.floppy_dialog(info.images).pick_file(native);
    }

    /// The pencil that marks a disk with writes that aren't saved, after its name, if `unsaved`
    fn format_unsaved_mark(unsaved: bool) -> String {
        if unsaved {
            format!(" {}", egui_material_icons::icons::ICON_EDIT)
        } else {
            String::new()
        }
    }

    /// The submenu of a disk the emulator keeps for its writes, in the menu of a drive
    fn draw_menu_kept_floppy(
        &mut self,
        ui: &mut egui::Ui,
        bus: &str,
        slot: &str,
        images: FloppyImages,
        kept: &KeptFloppy,
    ) {
        let label = format!("{} {}", egui_material_icons::icons::ICON_EDIT, kept.title);
        ui.menu_button(label, |ui| {
            ui.set_min_width(Self::SUBMENU_WIDTH);
            if ui.button("Insert").clicked() {
                self.insert_kept_floppy(bus, slot, images, kept);
            }
            // A disk with no file, such as a blank disk, has no file to write its changes to
            if kept.path.is_some() {
                if ui
                    .add_enabled(
                        kept.can_write,
                        egui::Button::new("Write changes to the file"),
                    )
                    .on_disabled_hover_text(
                        "Writeback only supported for MOOF, DiskCopy 4.2, raw and 2IMG files",
                    )
                    .clicked()
                {
                    self.emu.write_kept_floppy(kept.id);
                }
                if ui.button("Save a copy as...").clicked() {
                    self.save_floppy_image(FloppyDialogTarget::SaveCopy(kept.id));
                }
                if ui.button("Forget changes").clicked() {
                    self.emu.forget_kept_floppy(kept.id);
                }
            } else {
                if ui.button("Write to file...").clicked() {
                    self.save_floppy_image(FloppyDialogTarget::SaveAs(kept.id));
                }
                if ui.button("Forget disk").clicked() {
                    self.emu.forget_kept_floppy(kept.id);
                }
            }
        });
    }

    /// Opens the picker of Mac floppy images to save the disk that `target` names
    fn save_floppy_image(&mut self, target: FloppyDialogTarget) {
        self.floppy_dialog_target = target;
        self.floppy_dialog_images = FloppyImages::Mac;
        let native = self.settings.native_file_dialogs;
        self.floppy_dialog(FloppyImages::Mac).save_file(native);
    }

    /// If `path` is not already a MOOF and a sibling file with the same
    /// stem and a case-insensitive `.moof` extension exists, returns its
    /// path.
    fn moof_sibling(path: &Path) -> Option<PathBuf> {
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("moof"))
        {
            return None;
        }
        let stem = path.file_stem()?;
        let parent = path.parent()?;
        std::fs::read_dir(parent)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_stem() == Some(stem)
                    && p.extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("moof"))
            })
    }

    /// Loads `path`, an image of the kind `images`, into the drive in a slot, and makes it the
    /// first of the recent images of its kind, with writeback as `writeback` asks. For a Mac
    /// floppy image loaded as the settings say: if a sibling `.moof` is found alongside a
    /// non-MOOF image, prompts the user to choose. If the format has no writer but converting to
    /// MOOF would succeed, offers to save a sibling MOOF.
    pub fn request_load_floppy(
        &mut self,
        bus: &str,
        slot: &str,
        path: &Path,
        images: FloppyImages,
        wp: bool,
        writeback: WritebackRequest,
    ) {
        // The other kinds of images have no MOOF version. With writeback asked for otherwise
        // than by the settings, or with a disk of the file kept for its changes, the caller
        // picked the file to load.
        if images != FloppyImages::Mac
            || writeback != WritebackRequest::Settings
            || self.emu.find_kept_floppy(path).is_some()
        {
            self.load_floppy(bus, slot, path, images, wp, writeback);
        } else if let Some(moof) = Self::moof_sibling(path) {
            self.pending_confirm = PendingConfirm::MoofVariant {
                bus: bus.to_string(),
                slot: slot.to_string(),
                original: path.to_path_buf(),
                moof: moof.clone(),
                wp,
            };
            self.confirm_dialog.ask(
                "Load MOOF image instead?",
                format!(
                    "A MOOF version of this image was found alongside it:\n\n{}\n\n\
                     MOOF keeps the floppy's tracks exactly as they are, and is preferred.\n\
                     Load it instead?",
                    moof.display()
                ),
                vec!["Load MOOF".into(), "Load original".into(), "Cancel".into()],
            );
        } else if self.maybe_offer_moof_conversion(bus, slot, path, wp) {
            // Dialog opened; wait for answer.
        } else {
            self.load_floppy(bus, slot, path, images, wp, writeback);
        }
    }

    fn maybe_offer_moof_conversion(
        &mut self,
        bus: &str,
        slot: &str,
        path: &Path,
        wp: bool,
    ) -> bool {
        if wp || self.settings.convert_to_moof_mode == PromptChoice::Never {
            return false;
        }
        if snow_floppy::files::can_save_format(path) {
            // Format has a saver, no conversion needed.
            return false;
        }
        let moof_path = path.with_extension("moof");
        if moof_path.exists() {
            // Already has a MOOF sibling.
            return false;
        }

        // Try to parse and re-render as MOOF. If either step fails, the
        // format isn't convertible (e.g. flux tracks) and we silently
        // fall through to a plain load.
        let Ok(data) = std::fs::read(path) else {
            return false;
        };
        let Ok(image) = snow_floppy::loaders::Autodetect::load(
            &data,
            path.file_name().and_then(|s| s.to_str()),
        ) else {
            return false;
        };
        let mut moof_bytes = Vec::new();
        if snow_floppy::loaders::Moof::write(&image, &mut moof_bytes).is_err() {
            return false;
        }

        match self.settings.convert_to_moof_mode {
            PromptChoice::Always => {
                match std::fs::write(&moof_path, &moof_bytes) {
                    Ok(()) => self.load_mac_floppy(bus, slot, &moof_path, wp),
                    Err(e) => {
                        self.show_error(&format!(
                            "Could not save '{}': {}",
                            moof_path.display(),
                            e
                        ));
                        // Fall back to loading the original.
                        self.load_mac_floppy(bus, slot, path, wp);
                    }
                }
                true
            }
            PromptChoice::Ask => {
                self.pending_confirm = PendingConfirm::OfferMoofConversion {
                    bus: bus.to_string(),
                    slot: slot.to_string(),
                    original: path.to_path_buf(),
                    moof_path: moof_path.clone(),
                    moof_bytes,
                    wp,
                };
                self.confirm_dialog.ask_with_remember(
                    "Save MOOF copy?",
                    format!(
                        "This image format does not support writeback.\n\n\
                         Convert to MOOF copy as:\n{}\n\n\
                         so changes can be saved back to disk?\n\
                         (original image will be preserved)",
                        moof_path.display()
                    ),
                    vec![
                        "Convert to MOOF".into(),
                        "Load original".into(),
                        "Cancel".into(),
                    ],
                    "Remember my choice",
                );
                true
            }
            PromptChoice::Never => unreachable!(),
        }
    }

    /// Loads a Mac floppy image picked by the MOOF questions into the drive in a slot:
    /// write-protected if `wp`, else with writeback as the settings say
    fn load_mac_floppy(&mut self, bus: &str, slot: &str, path: &Path, wp: bool) {
        let writeback = WritebackRequest::Settings;
        self.load_floppy(bus, slot, path, FloppyImages::Mac, wp, writeback);
    }

    /// Loads the image file `path`, once it is picked, into the drive in a slot: decides what
    /// can be decided, asks what is left in one question, and loads
    fn load_floppy(
        &mut self,
        bus: &str,
        slot: &str,
        path: &Path,
        images: FloppyImages,
        wp: bool,
        writeback: WritebackRequest,
    ) {
        let kept = match self.emu.find_kept_floppy(path) {
            Some(kept) => KeptDisk::Ask(kept.id),
            None => KeptDisk::None,
        };
        let params = self.floppy_load_options(bus, slot, path, images, wp, writeback, kept);
        self.ask_or_apply_floppy_load(params);
    }

    /// Inserts a kept disk, with its changes, in the drive in a slot, which takes images of the
    /// kind `images`, with writeback as the settings say
    fn insert_kept_floppy(
        &mut self,
        bus: &str,
        slot: &str,
        images: FloppyImages,
        kept: &KeptFloppy,
    ) {
        let Some(path) = &kept.path else {
            // A disk with no file, such as a blank disk, has no writeback
            let mode = FloppyAccessMode::NoWriteback;
            self.emu.insert_kept_floppy(bus, slot, kept.id, mode);
            return;
        };
        let writeback = WritebackRequest::Settings;
        let kept = KeptDisk::Insert(kept.id);
        let params = self.floppy_load_options(bus, slot, path, images, false, writeback, kept);
        self.ask_or_apply_floppy_load(params);
    }

    /// The image file `path` can be loaded with writeback: Snow writes its format back, and may
    /// write to the file
    fn floppy_writeback_possible(path: &Path) -> bool {
        snow_floppy::files::can_write_back(path)
    }

    /// `floppy_writeback_possible()` for the image selected in the file picker, read again only
    /// when another image is selected. `cache` holds the last answer, with its path.
    fn floppy_writeback_possible_cached(cache: &mut Option<(PathBuf, bool)>, path: &Path) -> bool {
        if let Some((cached, possible)) = cache
            && cached == path
        {
            return *possible;
        }
        let possible = Self::floppy_writeback_possible(path);
        *cache = Some((path.to_path_buf(), possible));
        possible
    }

    /// Decides what a floppy load can, before anything is asked: the rules of write protection
    /// and writeback are here
    #[allow(clippy::too_many_arguments)]
    fn floppy_load_options(
        &self,
        bus: &str,
        slot: &str,
        path: &Path,
        images: FloppyImages,
        wp: bool,
        writeback: WritebackRequest,
        kept: KeptDisk,
    ) -> LoadFloppyParams {
        // No writeback for a write-protected disk, a format Snow can't write back, or a file Snow
        // may not write to. A drive that never writes loads its disks write-protected.
        let writeback = if wp || !Self::floppy_writeback_possible(path) {
            Some(false)
        } else {
            match (writeback, self.settings.writeback_mode) {
                (WritebackRequest::On, _) | (_, PromptChoice::Always) => Some(true),
                (_, PromptChoice::Never) => Some(false),
                (WritebackRequest::Settings, PromptChoice::Ask) => None,
                (WritebackRequest::SettingsNoQuestion, PromptChoice::Ask) => Some(false),
            }
        };
        LoadFloppyParams {
            bus: bus.to_string(),
            slot: slot.to_string(),
            path: path.to_path_buf(),
            images,
            write_protected: wp,
            writeback,
            kept,
        }
    }

    /// Asks the question a floppy load still needs, if any, else loads
    fn ask_or_apply_floppy_load(&mut self, params: LoadFloppyParams) {
        if let KeptDisk::Ask(_) = params.kept {
            self.ask_insert_kept(&params);
        } else if params.writeback.is_none() {
            self.confirm_dialog.ask_with_remember(
                "Enable floppy writeback?",
                "This image supports writeback (saving changes back to \
                 its source file as you make them).\n\n\
                 Enable writeback for this image?",
                vec!["Enable".into(), "Don't enable".into()],
                "Remember my choice",
            );
        } else {
            self.apply_floppy_load(params);
            return;
        }
        self.pending_confirm = PendingConfirm::LoadFloppy(params);
    }

    /// Asks whether to insert the kept disk of a load with its changes, or to forget them and
    /// load the image, and for writeback if it isn't decided
    fn ask_insert_kept(&mut self, params: &LoadFloppyParams) {
        // A disk with changes isn't inserted write-protected
        let (question, insert) = if params.write_protected {
            (
                "A floppy with changes can't be write-protected. Insert the floppy \
                 writable, with its changes, or load the image write-protected as it is \
                 and forget them?",
                "Insert writable, with changes",
            )
        } else {
            (
                "Insert the floppy with its changes, or load the image as it is and \
                 forget them?",
                "Insert with changes",
            )
        };
        let title = "Insert the floppy with its changes?";
        let body = format!(
            "Snow keeps changes to this image that aren't saved:\n\n{}\n\n{}",
            params.path.display(),
            question
        );
        let buttons = vec![
            insert.into(),
            "Load image, forget changes".into(),
            "Cancel".into(),
        ];
        if params.writeback.is_none() {
            self.confirm_dialog
                .ask_with_remember(title, body, buttons, "Enable writeback");
        } else {
            self.confirm_dialog.ask(title, body, buttons);
        }
    }

    /// Loads a floppy as decided: write-protected, or writable with writeback if it is on, after
    /// a backup of the file if the settings ask for one. A failed backup loads it without
    /// writeback.
    fn apply_floppy_load(&mut self, params: LoadFloppyParams) {
        let LoadFloppyParams {
            bus,
            slot,
            path,
            images,
            write_protected,
            writeback,
            kept,
        } = params;
        // A disk with changes isn't inserted write-protected
        let insert = matches!(kept, KeptDisk::Insert(_));
        let mode = if write_protected && !insert {
            FloppyAccessMode::WriteProtected
        } else if writeback != Some(true) {
            FloppyAccessMode::NoWriteback
        } else if self.settings.backup_on_writeback
            && let Err(e) = Self::floppy_backup_image(&path)
        {
            self.show_error(&format!("Could not back up '{}': {}", path.display(), e));
            FloppyAccessMode::NoWriteback
        } else {
            FloppyAccessMode::Writeback
        };
        match kept {
            KeptDisk::None => self.emu.load_floppy(&bus, &slot, &path, mode),
            KeptDisk::Insert(id) => self.emu.insert_kept_floppy(&bus, &slot, id, mode),
            KeptDisk::Forget(id) => {
                self.emu.forget_kept_floppy(id);
                self.emu.load_floppy(&bus, &slot, &path, mode);
            }
            KeptDisk::Ask(_) => unreachable!("The question comes first"),
        }
        self.settings.add_recent_floppy_image(images, &path);
    }

    fn floppy_backup_image(path: &Path) -> std::io::Result<()> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ts = chrono::Local::now().format("%Y-%m-%d %H%M%S");
        let mut backup_name = format!("{}-bak {}", stem, ts);
        if !ext.is_empty() {
            backup_name.push('.');
            backup_name.push_str(&ext);
        }
        let backup_path = parent.join(backup_name);
        std::fs::copy(path, &backup_path)?;
        log::info!(
            "Backed up '{}' to '{}'",
            path.display(),
            backup_path.display()
        );
        Ok(())
    }

    /// Like [`Self::request_load_floppy`] but picks the first free drive.
    /// Returns `false` if no drive is available; otherwise the load may be
    /// gated on a confirmation dialog.
    pub fn request_load_floppy_firstfree(
        &mut self,
        path: &Path,
        wp: bool,
        writeback: WritebackRequest,
    ) -> bool {
        for drive in self.emu.floppy_slots() {
            if drive.is_machine_drive() && drive.status.ejected {
                self.request_load_floppy(
                    &drive.bus,
                    &drive.slot,
                    path,
                    FloppyImages::Mac,
                    wp,
                    writeback,
                );
                return true;
            }
        }
        false
    }

    fn poll_winit_events(&mut self, ctx: &egui::Context) {
        if self.wev_recv.is_empty() {
            return;
        }

        while let Ok(wevent) = self.wev_recv.try_recv() {
            use egui_winit::winit::event::{KeyEvent, WindowEvent};
            use egui_winit::winit::keyboard::PhysicalKey;

            // Track occlusion regardless of UI state so we can throttle rendering.
            if let WindowEvent::Occluded(occluded) = &wevent {
                self.occluded = *occluded;
                continue;
            }

            // The modifiers of the capture shortcut can change while the UI has the keyboard
            match &wevent {
                WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            physical_key: PhysicalKey::Code(kc),
                            state,
                            ..
                        },
                    ..
                } => self
                    .capture_shortcut
                    .track_modifiers(*kc, state.is_pressed()),
                WindowEvent::Focused(false) => self.capture_shortcut.release_all(),
                _ => (),
            }

            if !self.ui_active {
                continue;
            }

            match wevent {
                WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            physical_key: PhysicalKey::Code(kc),
                            state,
                            repeat: false,
                            ..
                        },
                    ..
                } => {
                    if let Some((input, slot)) = self.joy_capture
                        && state.is_pressed()
                    {
                        if kc != egui_winit::winit::keyboard::KeyCode::Escape {
                            self.assign_joy_binding(input, slot, JoyBinding::Key(kc));
                        }
                        self.joy_capture = None;
                        continue;
                    }

                    if ctx.wants_keyboard_input() {
                        continue;
                    }

                    let available = self.can_grab_mouse();
                    match self
                        .capture_shortcut
                        .filter_key(kc, state.is_pressed(), available)
                    {
                        KeyUse::Machine => (),
                        KeyUse::ToggleCapture => {
                            if self.mouse_grabbed {
                                self.release_mouse_grab();
                            } else {
                                self.grab_mouse(ctx);
                            }
                            continue;
                        }
                        KeyUse::Ignore => continue,
                    }

                    if let Some(joy) = &mut self.iie_joystick
                        && joy.key(kc, state.is_pressed())
                    {
                        continue;
                    }

                    if let Some(k) = map_winit_keycode(kc, self.settings.cmd_key_mapping) {
                        self.emu.update_key(k, state.is_pressed());
                        if state.is_pressed() {
                            self.on_user_input();
                        }
                    } else {
                        log::warn!("Unknown key {:?}", kc);
                    }
                }
                _ => (),
            }
        }
    }

    /// Connects each display of a new machine to a widget. The first widget stays, with its
    /// settings, and each further display gets a new one.
    fn connect_displays(&mut self, displays: Vec<DisplayHandle>) {
        let model = self.emu.get_model().unwrap();
        // The widgets of the displays of the machine before
        self.displays.truncate(1);

        for (index, display) in displays.into_iter().enumerate() {
            if index > 0 {
                self.displays.push(FramebufferWidget::new(&self.egui_ctx));
            }
            self.displays[index].load_shader_defaults(model);
            self.displays[index].connect_receiver(display.receiver);
        }
    }

    /// Draws several displays as the guest arranges them, all at one scale: the display
    /// scale, no larger than the room, or the room when `fill`. `center` puts them in the
    /// middle of the room's height.
    fn draw_arranged(&mut self, ui: &mut egui::Ui, fill: bool, center: bool) {
        let size = |display: &FramebufferWidget| egui::Vec2::from(display.display_size::<f32>());
        let sizes: Vec<_> = self.displays.iter().map(size).collect();
        let (places, whole) = arrange(&sizes, self.emu.screens());
        let room = ui.available_size();
        let fits = if whole.x > 0.0 && whole.y > 0.0 {
            (room.x / whole.x).min(room.y / whole.y)
        } else {
            self.displays[0].scale
        };
        let scale = if fill {
            fits
        } else {
            self.displays[0].scale.min(fits)
        };
        if center {
            let padding = whole.y.mul_add(-scale, room.y) / 2.0;
            if padding > 0.0 {
                ui.allocate_space(egui::Vec2::from([1.0, padding]));
            }
        }
        let (area, _) = ui.allocate_exact_size(whole * scale, egui::Sense::hover());

        let algorithm = self.displays[0].scaling_algorithm;
        let shader = self.displays[0].shader_enabled;
        for (display, place) in self.displays.iter_mut().zip(places) {
            display.scaling_algorithm = algorithm;
            display.shader_enabled = shader;
            // A display with no picture yet is still drawn, which is when it takes its frames
            let rect = match place {
                Some(place) => egui::Rect::from_min_size(
                    area.min + place.min.to_vec2() * scale,
                    place.size() * scale,
                ),
                None => egui::Rect::from_min_size(area.min, egui::Vec2::ZERO),
            };
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                display.draw(ui, true);
            });
        }
    }

    /// The display a pointer position in window coordinates (egui points) is over, by its
    /// index, and where in its pixels. None if the position is outside the displays, or no
    /// display is hovered.
    ///
    /// In `raw_input_hook`, pass the position carried by the event if it has
    /// one: the hook runs before egui processes the input, so
    /// `ctx.pointer_latest_pos()` is still the previous frame's position there.
    fn get_machine_mouse_pos(&self, mouse_pos: egui::Pos2) -> Option<(usize, egui::Pos2)> {
        let over = |(_, display): &(usize, &FramebufferWidget)| display.has_pointer();
        let (index, framebuffer) = self.displays.iter().enumerate().find(over)?;

        let display_size = egui::Vec2::from(framebuffer.display_size());
        let fbrect = framebuffer.rect();
        let scale = framebuffer.scaling_factors_actual();
        let x = (mouse_pos.x - fbrect.left_top().x) * scale.x;
        let y = (mouse_pos.y - fbrect.left_top().y) * scale.y;
        if x < 0.0 || y < 0.0 || x > display_size.x || y > display_size.y {
            None
        } else {
            Some((index, egui::Pos2::from([x, y])))
        }
    }

    fn update_titlebar(&self, ctx: &egui::Context) {
        let wsname = self
            .workspace_file
            .as_ref()
            .and_then(|v| v.file_stem())
            .map(|v| v.to_string_lossy())
            .unwrap_or(std::borrow::Cow::Borrowed("Untitled workspace"));

        ctx.send_viewport_cmd(egui::ViewportCommand::Title(
            if let Some(m) = self.emu.get_model() {
                format!(
                    "Snow v{} - {} - {} ({})",
                    snow_core::build_version(),
                    wsname,
                    m,
                    if self.emu.is_running() {
                        "running"
                    } else {
                        "stopped"
                    }
                )
            } else {
                format!("Snow v{} - {}", snow_core::build_version(), wsname)
            },
        ));
    }

    fn open_model_dialog(&mut self) {
        self.model_dialog.open(
            self.settings.get_last_roms(),
            self.settings.get_last_card_roms(),
        );

        if std::mem::take(&mut self.model_dialog_prefill_pending) {
            // Prefill the dialog from the last loaded workspace
            self.model_dialog.prefill(
                self.workspace.model,
                self.workspace.get_rom_path().as_deref(),
                self.workspace.get_pram_path().as_deref(),
                self.workspace.get_extension_rom_path().as_deref(),
                &self.workspace.init_args,
                &self.workspace.devices(),
            );
        }
    }

    /// Makes a machine. Returns the devices of the list that the machine couldn't use, each
    /// with the reason, for the caller to show; None if the machine couldn't be made, which
    /// the user was told.
    #[allow(clippy::too_many_arguments)]
    fn load_rom_from_path(
        &mut self,
        path: &Path,
        extension_rom_path: Option<&Path>,
        devices: Vec<DeviceConfig>,
        pram_path: Option<&Path>,
        args: &EmulatorInitArgs,
        model: Option<MacModel>,
    ) -> Option<Vec<String>> {
        // Parse custom datetime from workspace if specified
        let custom_datetime = self.workspace.custom_datetime.as_ref().and_then(|s| {
            // Try parsing with time first, then date-only
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
                .or_else(|_| {
                    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                        .map(|d| d.and_hms_opt(12, 0, 0).unwrap())
                })
                .inspect_err(|e| {
                    log::warn!("Failed to parse custom_datetime '{}': {}", s, e);
                })
                .ok()
        });

        let refused = match self.emu.init_from_rom(
            path,
            extension_rom_path,
            devices,
            pram_path,
            args,
            model,
            self.workspace.get_shared_dir(),
            custom_datetime,
            self.nat_config(),
        ) {
            Ok(p) => {
                self.connect_displays(p.displays);
                self.show_next_mouse_toast();
                self.apply_workspace_bridges();
                Some(p.refused)
            }
            Err(e) => {
                self.show_error(&format!("Failed to load ROM file: {}", e));
                None
            }
        };

        // The devices of the machine as it was made
        let devices = self.emu.devices();
        let iie_card = devices
            .iter()
            .any(|config| matches!(config.function, FunctionConfig::AppleIIeCard(_)));
        self.iie_joystick = iie_card.then(|| {
            let mut joy = Joystick::new(args.iie_joystick_emulation);
            joy.set_bindings(self.joy_bindings());
            joy
        });

        // Re-synchronize the cached fast-forward states
        self.ff_on = args.start_fastforward;
        self.dynamic_ff_input_time = None;

        // Save to last used ROMs
        if let Some(model) = model {
            self.settings.set_last_rom(model, path);
            for config in &devices {
                // The Lisa's PROM holds its serial number: only its workspace keeps it
                if let (Some(device), Some(rom)) = (config.model, &config.rom)
                    && device != DeviceModel::LisaVideo
                {
                    self.settings.set_last_card_rom(device, rom);
                }
            }
        }

        self.workspace.set_rom_path(path);
        self.workspace.set_extension_rom_path(extension_rom_path);
        self.workspace.set_pram_path(pram_path);
        self.workspace.init_args = args.clone();
        self.workspace.model = model;
        refused
    }

    /// Tells the user which parts of a workspace couldn't be used
    fn show_workspace_unused(&mut self, unused: &[String]) {
        if !unused.is_empty() {
            self.show_error(&format!(
                "Parts of the workspace can't be used:\n\n{}",
                unused.join("\n")
            ));
        }
    }

    /// Makes a machine, and tells the user which devices it couldn't use
    #[allow(clippy::too_many_arguments)]
    fn load_rom_and_report(
        &mut self,
        path: &Path,
        extension_rom_path: Option<&Path>,
        devices: Vec<DeviceConfig>,
        pram_path: Option<&Path>,
        args: &EmulatorInitArgs,
        model: Option<MacModel>,
    ) {
        let refused =
            self.load_rom_from_path(path, extension_rom_path, devices, pram_path, args, model);
        if let Some(refused) = refused
            && !refused.is_empty()
        {
            self.show_error(&format!(
                "Some devices of the machine can't be used:\n\n{}",
                refused.join("\n")
            ));
        }
    }

    /// Start the workspace's serial bridges on a new emulator. Every start
    /// builds a machine without bridges, so a model change would otherwise
    /// drop them while the workspace and the menus still list them.
    // Only the file server updates the workspace here
    #[cfg_attr(not(feature = "afp_server"), allow(clippy::needless_pass_by_ref_mut))]
    fn apply_workspace_bridges(&mut self) {
        // Bridges given on the command line take precedence over the workspace
        for (idx, ch) in [SccCh::A, SccCh::B].into_iter().enumerate() {
            if self.pending_serial_bridges[idx].is_none()
                && let Some(config) = self.workspace.serial_bridges[idx].clone()
            {
                // A saved file server holds no settings: they come
                // from the workspace's own fields
                #[cfg(feature = "afp_server")]
                let config = if matches!(config, SerialBridgeConfig::AppleTalk { .. }) {
                    let Some(config) = self.afp_bridge_config() else {
                        self.workspace.serial_bridges[idx] = None;
                        continue;
                    };
                    // A folder deleted since the workspace was saved:
                    // the core refuses it with a message, and the
                    // menu shows the server off
                    let shared = matches!(
                        &config,
                        SerialBridgeConfig::AppleTalk { root, .. } if root.is_dir()
                    );
                    self.workspace.serial_bridges[idx] = shared.then(|| config.clone());
                    config
                } else {
                    config
                };
                let _ = self.emu.enable_serial_bridge(ch, config);
            }
        }
    }

    fn load_workspace(&mut self, path: Option<&Path>) {
        // The bridge the file server replaced belongs to the workspace
        // being left
        #[cfg(feature = "afp_server")]
        {
            self.afp_replaced_bridge = None;
        }
        // What can't be used of the workspace: the parts that can't be read, then the devices
        // that the machine refuses
        let mut unused = vec![];
        if let Some(path) = path {
            match Workspace::from_file(path) {
                Ok(mut ws) => {
                    unused = ws.take_unread();
                    self.workspace = ws;
                    self.workspace_file = Some(path.to_path_buf());
                    self.settings.add_recent_workspace(path);
                    self.model_dialog_prefill_pending = true;
                }
                Err(e) => self.show_error(&format!("Failed to load workspace\n\n{:?}", e)),
            }
        } else {
            // Clean workspace
            self.workspace = Default::default();
            self.workspace_file = None;
            self.workspace_dialog.config_mut().default_file_name = String::new();
            self.workspace_dialog.config_mut().initial_directory = Self::default_dir();
        }

        // Re-initialize stuff from newly loaded workspace
        self.load_windows = true;
        let bindings = self.joy_bindings();
        if let Some(joy) = &mut self.iie_joystick {
            joy.set_bindings(bindings);
        }
        self.displays[0].scale = self.workspace.viewport_scale;
        self.displays[0].scaling_algorithm = self.workspace.scaling_algorithm;
        self.displays[0].shader_enabled = self.workspace.shader_enabled;
        if let Some(rompath) = self.workspace.get_rom_path() {
            let extension_rom_path = self.workspace.get_extension_rom_path();
            let devices = self.workspace.devices();
            let pram_path = self.workspace.get_pram_path();
            let init_args = self.workspace.init_args.clone();
            let model = self.workspace.model;

            let refused = self.load_rom_from_path(
                &rompath,
                extension_rom_path.as_deref(),
                devices,
                pram_path.as_deref(),
                &init_args,
                model,
            );
            // If the machine couldn't be made, the user was told why
            if let Some(refused) = refused {
                unused.extend(refused);
                self.show_workspace_unused(&unused);
            }

            if let Some(floppy_path) = self.workspace.get_floppy_images().first().cloned()
                && floppy_path.exists()
                && !self.request_load_floppy_firstfree(
                    &floppy_path,
                    self.floppy_wp_default,
                    WritebackRequest::Settings,
                )
            {
                self.show_error(&format!(
                    "Cannot load floppy image: no free drive for {:?}",
                    floppy_path
                ));
            }
        } else {
            self.show_workspace_unused(&unused);
            self.emu.deinit();
            self.ff_on = false;
            self.dynamic_ff_input_time = None;
        }

        // Do this after the emulator is initialized so the shader defaults that get loaded are
        // overwritten.
        if !self.workspace.shader_configs.is_empty() {
            self.displays[0].import_config(self.workspace.shader_configs.clone());
        }
    }

    fn save_workspace(&mut self, path: &Path) {
        self.workspace.iie_joystick_bindings = Some(self.joy_bindings());
        self.workspace.viewport_scale = self.displays[0].scale;
        self.workspace.scaling_algorithm = self.displays[0].scaling_algorithm;
        self.workspace.shader_enabled = self.displays[0].shader_enabled;
        self.workspace.shader_configs = self.displays[0].export_config();
        if self.emu.is_initialized() {
            self.workspace.set_devices(self.emu.devices());
        }
        if let Err(e) = self.workspace.write_file(path) {
            self.show_error(&format!("Failed to save workspace: {}", e));
        }
    }

    /// The Apple IIe joystick bindings: the workspace's, else the
    /// settings' (a new workspace takes the latest)
    fn joy_bindings(&self) -> JoyBindings {
        self.workspace
            .iie_joystick_bindings
            .unwrap_or(self.settings.iie_joystick_bindings)
    }

    /// Sets the joystick bindings in the settings (saved) and in the
    /// workspace, and passes them on to the joystick
    fn set_joy_bindings(&mut self, bindings: JoyBindings) {
        self.settings.iie_joystick_bindings = bindings;
        self.settings.save();
        self.workspace.iie_joystick_bindings = Some(bindings);
        if let Some(joy) = &mut self.iie_joystick {
            joy.set_bindings(bindings);
        }
    }

    /// Binds `binding` to a joystick input
    fn assign_joy_binding(&mut self, input: JoyInput, slot: usize, binding: JoyBinding) {
        let mut bindings = self.joy_bindings();
        assign(&mut bindings, input, slot, binding);
        self.set_joy_bindings(bindings);
    }

    /// The Apple IIe joystick mapping window: up to three keys or
    /// controller buttons per joystick input
    fn draw_joy_mapping(&mut self, ctx: &egui::Context) {
        let mut open = self.joy_mapping_open;
        let mut bindings = self.joy_bindings();
        let mut changed = false;
        egui::Window::new("Apple IIe joystick mapping")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(
                    "Click a choice, then press a key or a controller button \
                     (Esc cancels). Right-click clears a choice. Any of the choices \
                     of an input works; a key or button is used once.",
                );
                ui.separator();
                egui::Grid::new("joy_mapping_grid").show(ui, |ui| {
                    for input in JoyInput::iter() {
                        ui.label(input.to_string());
                        for (slot, binding) in bindings[input as usize].iter_mut().enumerate() {
                            let text = if self.joy_capture == Some((input, slot)) {
                                "Press a key or button...".to_string()
                            } else {
                                binding.map_or("-".to_string(), |b| b.to_string())
                            };
                            let resp =
                                ui.add(egui::Button::new(text).min_size([130.0, 0.0].into()));
                            if resp.clicked() {
                                self.joy_capture = Some((input, slot));
                            }
                            if resp.secondary_clicked() {
                                *binding = None;
                                self.joy_capture = None;
                                changed = true;
                            }
                        }
                        ui.end_row();
                    }
                });
                ui.separator();
                if ui.button("Reset to defaults").clicked() {
                    bindings = default_bindings();
                    self.joy_capture = None;
                    changed = true;
                }
            });
        self.joy_mapping_open = open;
        if !open {
            self.joy_capture = None;
        }
        if changed {
            self.set_joy_bindings(bindings);
        }
    }

    fn sync_windows(&mut self, ctx: &egui::Context) {
        if self.load_windows {
            ctx.memory_mut(|m| m.reset_areas());
            self.load_windows = false;
            return;
        }
        ctx.memory(|m| {
            for &n in Workspace::WINDOW_NAMES {
                if let Some(r) = m.area_rect(egui::Id::from(n)) {
                    self.workspace.save_window(n, r);
                }
            }
        });
    }

    fn floppy_dialog_side_update(&mut self, d: Option<DirectoryEntry>) -> Result<()> {
        self.floppy_dialog_last = d.clone();
        self.floppy_dialog_last_image = None;

        let Some(d) = d else { return Ok(()) };
        if !d.is_file() {
            return Ok(());
        }
        if fs::metadata(d.as_path())?.len() > (40 * 1024 * 1024) {
            return Ok(());
        }
        let data = fs::read(d.as_path())?;
        self.floppy_dialog_last_type = snow_floppy::loaders::Autodetect::detect(&data).ok();
        self.floppy_dialog_last_image =
            snow_floppy::loaders::Autodetect::load(&data, Some(d.file_name())).ok();

        Ok(())
    }

    fn state_dialog_side_update(
        &mut self,
        ctx: &egui::Context,
        d: Option<DirectoryEntry>,
    ) -> Result<()> {
        self.state_dialog_last = d.clone();
        self.state_dialog_last_header = None;

        let Some(d) = d else { return Ok(()) };
        if !d.is_file() {
            return Ok(());
        }
        let header = load_state_header(&mut File::open(d.as_path())?)?;
        self.state_dialog_screenshot = crate::util::image::load_png_from_bytes_as_texture(
            ctx,
            &header.screenshot,
            "state_screenshot",
        )
        .map_err(|e| anyhow!("State image load failed: {:?}", e))?;
        self.state_dialog_last_header = Some(header);

        Ok(())
    }

    fn screenshot(&mut self) {
        let Some(mut p) = dirs::desktop_dir().or_else(|| std::env::current_dir().ok()) else {
            self.show_error(&"Failed finding screenshot directory");
            return;
        };

        let filename = format!(
            "Snow screenshot {}.png",
            chrono::Local::now().format("%Y-%m-%d %H-%M-%S")
        );
        p.push(&filename);
        if let Err(e) = self.displays[0].write_screenshot_file(p) {
            self.show_error(&format!("Failed to write screenshot: {}", e));
        }
        self.toasts.add(
            egui_toast::Toast::default()
                .text(format!("Saved screenshot to desktop as '{}'", filename))
                .options(
                    egui_toast::ToastOptions::default()
                        .duration(Self::TOAST_DURATION)
                        .show_progress(true),
                ),
        );
    }

    fn type_clipboard(&mut self) {
        let text = match arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
            Ok(t) => t,
            Err(e) => {
                self.show_error(&format!("Failed to read clipboard: {}", e));
                return;
            }
        };

        if text.is_empty() {
            return;
        }

        self.type_clipboard_queue.clear();
        for ch in text.chars() {
            if let Some(ks) = char_to_keystroke(ch) {
                self.type_clipboard_queue.push_back(ks);
            }
        }
        self.type_clipboard_delay = 0;
    }

    /// Tells the emulator what memory the open windows are looking at
    fn update_memory_notifiers(&mut self) {
        let visible = self.emu.is_initialized() && !self.is_ui_hidden();
        self.emu.set_memory_notifier(
            NOTIFIER_DISASSEMBLY,
            (visible && self.workspace.disassembly_open).then_some(MemoryNotifierRange {
                addr: 0,
                len: DISASSEMBLY_LENGTH,
                view: if self.workspace.disassembly_physical {
                    InspectView::Physical
                } else {
                    InspectView::Program
                },
                follow_pc: true,
            }),
        );
        self.emu.set_memory_notifier(
            NOTIFIER_MEMORY,
            (visible && self.workspace.memory_open).then(|| self.memory.range()),
        );
        let watchpoints_open = visible && self.workspace.watchpoints_open;
        for (id, range) in self.watchpoints.ranges() {
            self.emu
                .set_memory_notifier(id, watchpoints_open.then_some(range));
        }
        for id in self.watchpoints.take_removed() {
            self.emu.set_memory_notifier(id, None);
        }
    }

    /// Copies text from the emulated Mac's clipboard to the host clipboard.
    fn copy_from_emulator(&self) {
        self.emu.read_scrap_text();
    }

    /// Puts what the emulator found on the emulated Mac's clipboard on the host
    /// clipboard.
    fn finish_copy_from_emulator(&mut self, scrap_text: Option<String>) {
        match scrap_text {
            Some(text) if !text.is_empty() => {
                match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(&text)) {
                    Ok(_) => {
                        self.toasts.add(
                            Toast::default()
                                .text("Copied text from emulator to clipboard")
                                .kind(ToastKind::Info)
                                .options(
                                    ToastOptions::default()
                                        .duration(Self::TOAST_DURATION)
                                        .show_progress(true),
                                ),
                        );
                    }
                    Err(e) => {
                        self.show_error(&format!("Failed to write clipboard: {}", e));
                    }
                }
            }
            _ => {
                self.toasts.add(
                    Toast::default()
                        .text("No text found in emulator clipboard")
                        .kind(ToastKind::Warning)
                        .options(
                            ToastOptions::default()
                                .duration(Self::TOAST_DURATION)
                                .show_progress(true),
                        ),
                );
            }
        }
    }

    /// Processes the clipboard typing queue, sending one keystroke per frame.
    fn process_type_clipboard_queue(&mut self) {
        if self.type_clipboard_queue.is_empty() {
            return;
        }

        // Delay between keystrokes to give the emulated OS time to process
        if self.type_clipboard_delay > 0 {
            self.type_clipboard_delay -= 1;
            return;
        }

        if let Some(ks) = self.type_clipboard_queue.pop_front() {
            const SHIFT_SCANCODE: u8 = 0x38;
            if ks.shift {
                self.emu.update_key(SHIFT_SCANCODE, true);
            }
            self.emu.update_key(ks.scancode, true);
            self.emu.update_key(ks.scancode, false);
            if ks.shift {
                self.emu.update_key(SHIFT_SCANCODE, false);
            }
            self.type_clipboard_delay = 2;
        }
    }

    #[allow(clippy::needless_pass_by_value)]
    fn uniform_action(&mut self, action: UniformAction) {
        match action {
            UniformAction::None => (),
            UniformAction::AddressWatch(a, t) => {
                self.workspace.watchpoints_open = true;
                self.watchpoints
                    .add_watchpoint(a, false, t, format!("{:08X}", a));
            }
            UniformAction::Breakpoint(breakpoint) => {
                self.workspace.breakpoints_open = true;
                self.emu.set_breakpoint(breakpoint);
            }
            UniformAction::AddressMemoryViewer(addr) => {
                self.workspace.memory_open = true;
                self.memory.go_to_logical_address(addr);
            }
            UniformAction::ShowError(s) => {
                self.show_error(&s);
            }
        }
    }

    fn handle_model_selection_result(&mut self, result: &ModelSelectionResult) {
        // The devices that the dialog describes, and the SCSI devices of the machine, which
        // go to the new one
        let mut devices = result.devices.clone();
        let scsi = self.emu.devices().into_iter();
        devices.extend(scsi.filter(|config| config.bus == bus_id::SCSI));
        self.load_rom_and_report(
            &result.main_rom_path,
            result.extension_rom_path.as_deref(),
            devices,
            result.pram_path.as_deref(),
            &result.init_args,
            Some(result.model),
        );
        self.last_running = false;
    }

    fn update_snowflakes(&mut self, screen_size: egui::Vec2) {
        // Only update snowflakes if About dialog is open
        if !self.about_dialog.is_open() {
            self.snowflakes.clear();
            return;
        }

        let now = Instant::now();
        let delta_time = now.duration_since(self.last_snowflake_time).as_secs_f32();
        self.last_snowflake_time = now;

        // Spawn new snowflakes
        self.snowflake_spawn_timer += delta_time;
        if self.snowflake_spawn_timer > 0.1 {
            // Spawn every 100ms
            self.snowflake_spawn_timer = 0.0;
            if self.snowflakes.len() < 50 {
                // Limit to 50 snowflakes
                self.snowflakes.push(Snowflake::new(screen_size.x));
            }
        }

        // Update existing snowflakes
        for snowflake in &mut self.snowflakes {
            snowflake.update(delta_time);
        }

        // Remove snowflakes that are off screen
        self.snowflakes
            .retain(|snowflake| !snowflake.is_off_screen(screen_size.y));
    }

    fn draw_snowflakes(&self, ui: &egui::Ui) {
        if self.about_dialog.is_open() {
            for snowflake in &self.snowflakes {
                snowflake.draw(ui);
            }
        }
    }

    /// This function nukes the Cmd+Q shortcut from the menubar so that this common classic
    /// MacOS shortcut doesn't lead to users inadvertently terminating the emulator.
    ///
    /// https://github.com/twvd/snow/issues/106
    #[cfg(target_os = "macos")]
    fn patch_macos_menubar(&self) {
        use objc2_app_kit::NSApplication;
        use objc2_foundation::ns_string;

        unsafe extern "C" {
            static NSApp: Option<&'static NSApplication>;
        }

        unsafe {
            if let Some(app) = NSApp
                && let Some(main_menu) = app.mainMenu()
            {
                // Find the first menubar dropdown ('Snow')
                if let Some(item) = main_menu.itemAtIndex(0)
                    && let Some(app_menu) = item.submenu()
                {
                    // Find the quit item, last one in the menu
                    if let Some(quit) = app_menu.itemAtIndex(app_menu.numberOfItems() - 1) {
                        // Remove the keyboard shortcut so Cmd+Q doesn't terminate the emulator
                        quit.setKeyEquivalent(ns_string!(""));
                    }
                }
            }
        }
    }

    fn create_temp_iso<P: AsRef<Path>>(paths: &[P]) -> Result<PathBuf> {
        // ISO-9660 interchange level 2 is max 31 characters
        const MAX_FILENAME_LEN: usize = 30;

        let mut files = hadris_iso::FileInput::empty();
        for p in paths.iter().map(|p| p.as_ref()) {
            if !p.is_file() {
                log::warn!("Skipping {}: not a file", p.display());
                continue;
            }

            let stem = p
                .file_stem()
                .map(|p| p.to_string_lossy().to_string())
                .context("Failed to parse filename")?;

            // Sanitize the extension to uppercase and max 3 characters alpha-numeric
            let mut extension = p
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_uppercase()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(3)
                .collect::<String>();
            if !extension.is_empty() {
                extension = format!(".{}", extension);
            }

            // Sanitize the filename as per ISO-9660 allowed characters and extension
            let mut new_filename = stem
                .chars()
                .map(|c| {
                    if c.is_alphanumeric() || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>();
            assert!(extension.len() <= 4);

            // Truncate to maximum length, before the extension
            let max_len = MAX_FILENAME_LEN - extension.len();
            if new_filename.len() > max_len {
                // We have to truncate
                for n in 1.. {
                    let suffix = format!("_{}", n);
                    let truncated_filename =
                        format!("{}{}", &new_filename[..(max_len - suffix.len())], suffix);
                    let check_filename = format!("{}{}", truncated_filename, extension);
                    if files.get(&check_filename).is_none() {
                        new_filename = truncated_filename;
                        break;
                    }
                }
            }
            new_filename.push_str(&extension);
            assert!(new_filename.len() <= MAX_FILENAME_LEN);

            files.append(hadris_iso::File {
                path: new_filename,
                data: hadris_iso::FileData::File(p.to_path_buf()),
            });
        }
        let options = hadris_iso::FormatOption::default()
            .with_files(files)
            .with_volume_name("SNOW".to_string());
        let mut imgpath = env::temp_dir();
        imgpath.push(format!("snow_tmp_iso_{}.iso", rand::rng().random::<u64>()));
        hadris_iso::IsoImage::format_file(&imgpath, options)?;
        Ok(imgpath)
    }

    fn load_statefile<P: AsRef<Path>>(&mut self, path: P) {
        match self.emu.init_from_statefile(
            path.as_ref(),
            self.workspace.get_shared_dir(),
            self.workspace.pause_on_state_load,
        ) {
            Ok(p) => {
                self.connect_displays(p.displays);
                self.show_next_mouse_toast();
                // The network of the NAT gateway isn't in a save state
                self.emu.set_nat_config(self.nat_config());
                // Images created by restoring the state
                for f in p.temp_files {
                    if !self.temp_files.contains(&f) {
                        self.temp_files.push(f);
                    }
                }
            }
            Err(e) => self.show_error(&format!("Failed to load state file: {:?}", e)),
        }
    }

    fn load_dropped_file(&mut self, path: &Path) {
        let Some(ext) = path
            .extension()
            .map(|p| p.to_ascii_lowercase().to_string_lossy().to_string())
        else {
            self.toasts.add(
                Toast::new()
                    .text("Unrecognized file dropped")
                    .options(
                        egui_toast::ToastOptions::default()
                            .duration(Self::TOAST_DURATION)
                            .show_progress(true),
                    )
                    .kind(ToastKind::Warning),
            );
            return;
        };

        // Try to detect and load floppy images
        if snow_floppy::loaders::ImageType::all_extensions()
            .into_iter()
            .any(|s| ext.eq_ignore_ascii_case(s))
        {
            let Ok(md) = fs::metadata(path) else {
                return;
            };
            if md.len() < (40 * 1024 * 1024) {
                let Ok(image) = fs::read(path) else {
                    return;
                };
                if snow_floppy::loaders::Autodetect::detect(&image).is_ok()
                    || self.emu.is_short_floppy_image(path)
                {
                    if !self.request_load_floppy_firstfree(
                        path,
                        self.floppy_wp_default,
                        WritebackRequest::Settings,
                    ) {
                        self.toasts.add(
                            Toast::new()
                                .text("Cannot load floppy image: no free drive")
                                .kind(ToastKind::Error),
                        );
                    }
                    return;
                }
            }
        }

        match ext.as_ref() {
            "rom" => {
                self.load_rom_and_report(
                    path,
                    None,
                    vec![],
                    None,
                    &EmulatorInitArgs::default(),
                    None,
                );
            }
            "snoww" => self.load_workspace(Some(path)),
            "snows" => self.load_statefile(path),
            "iso" | "toast" | "cue" => {
                if !self.emu.scsi_load_cdrom_firstfree(path) {
                    self.toasts.add(
                        Toast::new()
                            .text("Cannot load CD-ROM image: no free drive")
                            .kind(ToastKind::Error),
                    );
                }
            }
            "img" | "hda" => {
                // If this was a floppy image (.img), it would have been caught earlier
                // by the floppy loader already.
                if let Some(s) = crate::util::mac::hdd_sanitycheck(path) {
                    self.toasts.add(
                        Toast::default()
                            .text(s)
                            .options(ToastOptions::default())
                            .kind(ToastKind::Warning),
                    );
                }
                if !self.emu.scsi_attach_hdd_firstfree(path) {
                    self.toasts.add(
                        Toast::new()
                            .text("Cannot load hard drive image: no free SCSI slot")
                            .kind(ToastKind::Error),
                    );
                }
            }
            _ => {
                self.toasts.add(
                    Toast::new()
                        .text("Unrecognized file dropped")
                        .options(
                            egui_toast::ToastOptions::default()
                                .duration(Self::TOAST_DURATION)
                                .show_progress(true),
                        )
                        .kind(ToastKind::Warning),
                );
            }
        }
    }
}

impl eframe::App for SnowGui {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        ctx.plugin_or_default::<egui_async::EguiAsyncPlugin>();

        if self.first_draw {
            #[cfg(target_os = "macos")]
            {
                self.patch_macos_menubar();
            }
            self.update_titlebar(ctx);
            self.first_draw = false;
        }

        // Check for dropped files
        // Only do this if there's no file dialogs open to avoid the drag-drop event
        // to be handled twice.
        if self.ui_active {
            ctx.input(|i| {
                for p in i.raw.dropped_files.iter().filter_map(|p| p.path.as_ref()) {
                    self.load_dropped_file(p);
                }
            });
        }

        self.sync_windows(ctx);
        self.poll_winit_events(ctx);
        if self.emu.is_initialized()
            && let Some(joy) = &mut self.iie_joystick
            && let Some(port) = joy.poll()
        {
            self.emu.set_iie_game_port(port);
        }
        if let Some(joy) = &mut self.iie_joystick
            && let Some(button) = joy.take_pressed_button()
            && let Some((input, slot)) = self.joy_capture.take()
        {
            self.assign_joy_binding(input, slot, JoyBinding::Pad(button));
        }
        self.process_type_clipboard_queue();
        self.uniform_action(UNIFORM_ACTION.take());

        // Dynamic fast-forward: resume FF speed after inactivity
        if self.settings.dynamic_fastforward
            && self.ff_on
            && let Some(t) = self.dynamic_ff_input_time
            && t.elapsed() >= Duration::from_millis(Self::DYNAMIC_FF_RESUME_MS)
        {
            self.emu.set_speed(self.ff_target_speed());
            self.dynamic_ff_input_time = None;
        }

        if self.emu.poll() {
            // Change in emulator state
            if self.last_running != self.emu.is_running() {
                self.last_running = self.emu.is_running();
                self.update_titlebar(ctx);
            }
            if self.last_iie_in_front != self.emu.iie_in_front() {
                self.last_iie_in_front = self.emu.iie_in_front();
                self.update_iie_mouse(ctx);
            }
            self.registers.update_regs(self.emu.get_regs().clone());

            // Apply pending serial bridges from CLI args (once, when emulator initializes)
            if self.emu.is_initialized() && !self.serial_bridges_applied {
                for (idx, ch) in [SccCh::A, SccCh::B].iter().enumerate() {
                    if let Some(config) = self.pending_serial_bridges[idx].take() {
                        let _ = self.emu.enable_serial_bridge(*ch, config);
                    }
                }
                self.serial_bridges_applied = true;
            }

            while let Some((t, msg)) = self.emu.take_message() {
                self.toasts.add(match t {
                    UserMessageType::Success => Toast::default()
                        .options(
                            ToastOptions::default()
                                .show_progress(true)
                                .duration(Self::TOAST_DURATION),
                        )
                        .text(msg)
                        .kind(ToastKind::Success),
                    UserMessageType::Notice => Toast::default()
                        .options(
                            ToastOptions::default()
                                .show_progress(true)
                                .duration(Self::TOAST_DURATION),
                        )
                        .text(msg)
                        .kind(ToastKind::Info),
                    UserMessageType::Warning => Toast::default()
                        .options(
                            ToastOptions::default()
                                .show_progress(true)
                                .duration_in_seconds(5.0),
                        )
                        .text(msg)
                        .kind(ToastKind::Warning),
                    UserMessageType::Error => Toast::default()
                        .options(ToastOptions::default())
                        .text(msg)
                        .kind(ToastKind::Error),
                });
            }
            if self.emu.is_initialized() {
                let running = self.emu.is_running();
                let cycles = self.emu.get_cycles();
                let new_stop = !running && cycles != self.last_stop_cycles;
                if !running {
                    self.last_stop_cycles = cycles;
                }
                self.memory.set_machine_state(running, new_stop);
                self.watchpoints.set_machine_state(running, new_stop);
            }
            if let Some(Some(addr)) = self.emu.take_memory_search_result() {
                self.memory.go_to_address(addr);
            }
            if let Some(scrap_text) = self.emu.take_scrap_text() {
                self.finish_copy_from_emulator(scrap_text);
            }
            while let Some((id, addr, data)) = self.emu.take_memory_notification() {
                if id == NOTIFIER_MEMORY {
                    self.memory.update_memory(addr, data);
                } else if id >= NOTIFIER_WATCHPOINTS {
                    self.watchpoints
                        .update_memory(id, addr, &data, self.emu.get_cycles());
                }
            }
        }

        self.toasts.show(ctx);

        if self
            .mode_toast_hide_requested
            .swap(false, Ordering::Relaxed)
        {
            self.settings.hide_mode_toasts = true;
            self.settings.save();
        }
        if self
            .next_mouse_toast_hide_requested
            .swap(false, Ordering::Relaxed)
        {
            self.settings.hide_next_mouse_toast = true;
            self.settings.save();
        }

        self.ui_active = true;

        // Error modal
        let mut error_open = self.error_dialog_open;
        egui::Window::new("Error")
            .open(&mut error_open)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui_material_icons::icons::ICON_WARNING);
                    ui.label(&self.error_string);
                });
                ui.vertical_centered(|ui| {
                    if ui.button("OK").clicked() {
                        self.error_dialog_open = false;
                    }
                });
            });
        self.error_dialog_open &= error_open;
        self.ui_active &= !self.error_dialog_open;

        self.draw_joy_mapping(ctx);

        #[cfg(feature = "afp_server")]
        {
            let mut open = self.afp_advanced_open;
            let mut changed = false;
            egui::Window::new("AppleShare advanced settings")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    let s = &mut self.workspace.afp_settings;
                    ui.add(
                        egui::DragValue::new(&mut s.scan_depth)
                            .range(1..=64)
                            .prefix("Desktop scan depth: "),
                    );
                    ui.add(
                        egui::DragValue::new(&mut s.scan_entries_cap)
                            .range(100_000..=100_000_000)
                            .speed(100_000)
                            .prefix("Desktop scan entry cap: "),
                    );
                    ui.label("Hidden files:");
                    ui.horizontal(|ui| {
                        use snow_core::mac::serial_bridge::AfpHiddenFiles::*;
                        ui.selectable_value(&mut s.hidden_files, Hide, Hide.to_string());
                        ui.selectable_value(&mut s.hidden_files, Invisible, Invisible.to_string());
                        ui.selectable_value(&mut s.hidden_files, Show, Show.to_string());
                    });
                    ui.checkbox(&mut s.follow_symlinks, "Follow symlinks inside the share");
                    ui.checkbox(
                        &mut s.mangle_case_clashes,
                        "Mangle names that differ only in case or accent encoding",
                    );
                    if s.mangle_case_clashes {
                        ui.colored_label(egui::Color32::YELLOW, "Slower in large folders.");
                    }
                    ui.separator();
                    ui.label("Metadata containers to probe:");
                    ui.checkbox(
                        &mut s.probe_apple_double,
                        "AppleDouble (._ and .AppleDouble)",
                    );
                    ui.separator();
                    ui.checkbox(&mut s.wire_debug, "Wire debug logging (hex dumps)");
                    ui.small("Logs every LocalTalk frame and AFP command, for protocol diagnosis.");
                    changed = self.workspace.afp_settings != self.afp_advanced_snapshot;
                });
            if open != self.afp_advanced_open {
                // The dialog closed: apply the changes to a running
                // server
                self.afp_advanced_open = open;
                if changed {
                    let active = matches!(
                        &self.workspace.serial_bridges[1],
                        Some(SerialBridgeConfig::AppleTalk { .. })
                    );
                    // Wire debug alone takes effect at once; the other
                    // settings rebuild the server
                    let settings = self.workspace.afp_settings;
                    let others_changed = snow_core::mac::serial_bridge::AfpSettings {
                        wire_debug: settings.wire_debug,
                        ..self.afp_advanced_snapshot
                    } != settings;
                    if !others_changed {
                        snow_core::mac::serial_bridge::afp_set_wire_debug(settings.wire_debug);
                    } else if active && self.emu.is_initialized() {
                        self.apply_afp_bridge();
                    }
                }
            }
        }

        // The network of the NAT gateway
        #[cfg(feature = "ethernet_nat")]
        {
            self.nat_dialog.update(ctx);
            self.ui_active &= !self.nat_dialog.is_open();
            if let Some(result) = self.nat_dialog.take_result() {
                self.workspace.nat_network = Some(result.config);
                if result.save_default {
                    self.settings.nat_network = Some(result.config);
                    self.settings.save();
                }
                self.emu.set_nat_config(result.config);
            }
        }

        // Advanced options of a hard disk
        self.disk_options_dialog.update(ctx);
        self.ui_active &= !self.disk_options_dialog.is_open();
        if let Some(result) = self.disk_options_dialog.take_result() {
            self.emu
                .set_scsi_name(&result.bus, &result.slot, result.scsi_name);
        }

        // Create disk image dialog
        self.create_disk_dialog.update(ctx, frame, &self.settings);
        self.ui_active &= !self.create_disk_dialog.is_open();
        if let Some(result) = self.create_disk_dialog.take_result() {
            match self.try_create_image(&result) {
                Ok(()) => {
                    if result.limited == Some(true) {
                        self.warn_lisa_disk_size(&result.bus, &result.filename);
                    }
                }
                Err(e) => self.show_error(&format!("Failed to create image: {}", e)),
            }
        }

        // Model selection/'Load ROM' dialog
        self.model_dialog.update(ctx, frame, &self.settings);
        self.ui_active &= !self.model_dialog.is_open();
        if let Some(result) = self.model_dialog.take_result() {
            self.handle_model_selection_result(&result);
        }

        // About dialog
        self.about_dialog.update(ctx);
        self.ui_active &= !self.about_dialog.is_open();

        // Confirmation dialog
        self.confirm_dialog.update(ctx);
        self.ui_active &= !self.confirm_dialog.is_open();
        if let Some(answer) = self.confirm_dialog.take_answer() {
            match std::mem::take(&mut self.pending_confirm) {
                PendingConfirm::MoofVariant {
                    bus,
                    slot,
                    original,
                    moof,
                    wp,
                } => {
                    let target = match answer.button {
                        0 => Some(moof),     // Load MOOF
                        1 => Some(original), // Load original
                        _ => None,           // Cancel
                    };
                    if let Some(p) = target {
                        self.load_mac_floppy(&bus, &slot, &p, wp);
                    }
                }
                PendingConfirm::LoadFloppy(mut params) => match (params.kept, answer.button) {
                    // "Insert the floppy with its changes?", whose checkbox asks for writeback if
                    // it isn't decided
                    (KeptDisk::Ask(id), 0 | 1) => {
                        params.kept = if answer.button == 0 {
                            KeptDisk::Insert(id)
                        } else {
                            KeptDisk::Forget(id)
                        };
                        params.writeback = params.writeback.or(Some(answer.remember));
                        self.apply_floppy_load(params);
                    }
                    (KeptDisk::Ask(_), _) => {} // Cancel
                    // "Enable floppy writeback?"
                    _ => {
                        let enable = answer.button == 0;
                        params.writeback = Some(enable);
                        self.apply_floppy_load(params);
                        if answer.remember {
                            self.settings.writeback_mode = if enable {
                                PromptChoice::Always
                            } else {
                                PromptChoice::Never
                            };
                            self.settings.save();
                        }
                    }
                },
                PendingConfirm::OfferMoofConversion {
                    bus,
                    slot,
                    original,
                    moof_path,
                    moof_bytes,
                    wp,
                } => {
                    match answer.button {
                        0 => match std::fs::write(&moof_path, &moof_bytes) {
                            Ok(()) => self.load_mac_floppy(&bus, &slot, &moof_path, wp),
                            Err(e) => self.show_error(&format!(
                                "Could not save '{}': {}",
                                moof_path.display(),
                                e
                            )),
                        },
                        1 => self.load_mac_floppy(&bus, &slot, &original, wp),
                        _ => {} // Cancel
                    }
                    // Cancel never persists a remembered choice.
                    if answer.remember && answer.button != 2 {
                        self.settings.convert_to_moof_mode = if answer.button == 0 {
                            PromptChoice::Always
                        } else {
                            PromptChoice::Never
                        };
                        self.settings.save();
                    }
                }
                PendingConfirm::None => {}
            }
        }

        // Update snowflakes
        self.update_snowflakes(ctx.content_rect().size());

        // Log window
        persistent_window!(&self, "Log")
            .open(&mut self.workspace.log_open)
            .show(ctx, |ui| {
                egui_logger::logger_ui().show(ui);
                ui.allocate_space(ui.available_size());
            });

        // Floppy image picker of the kind of image it was opened for. The Mac's shows what the
        // selected image holds.
        let images = self.floppy_dialog_images;
        let writable = self.floppy_dialog_writable;
        let mut last = None;
        let mut picked = None;
        if let Some(dialog) = self
            .floppy_dialogs
            .get_mut(Self::floppy_images_label(images))
        {
            dialog.update_with_right_panel_ui(ctx, frame, &mut |ui, dia| match images {
                    FloppyImages::Mac => {
                        if dia.selected_entry().is_some() {
                            last = dia.selected_entry().cloned();
                            if let Some(img) = &self.floppy_dialog_last_image {
                                let metadata = img.get_metadata();
                                egui::Grid::new("floppy_dialog_metadata").show(ui, |ui| {
                                    ui.label(egui::RichText::new("Title").strong());
                                    ui.label(metadata.get("title").map_or("", |v| truncate(v, 20)));
                                    ui.end_row();
                                    ui.label(egui::RichText::new("Subtitle").strong());
                                    ui.label(metadata.get("subtitle").map_or("", |v| truncate(v, 20)));
                                    ui.end_row();
                                    ui.label(egui::RichText::new("Developer").strong());
                                    ui.label(metadata.get("developer").map_or("", |v| truncate(v, 20)));
                                    ui.end_row();
                                    ui.label(egui::RichText::new("Publisher").strong());
                                    ui.label(metadata.get("publisher").map_or("", |v| truncate(v, 20)));
                                    ui.end_row();
                                    ui.label(egui::RichText::new("Version").strong());
                                    ui.label(metadata.get("version").map_or("", |v| truncate(v, 20)));
                                    ui.end_row();
                                    ui.label("");
                                    ui.end_row();
                                    ui.label(egui::RichText::new("Disk name").strong());
                                    ui.label(metadata.get("disk_name").map_or("", |v| truncate(v, 20)));
                                    ui.end_row();
                                    ui.label(egui::RichText::new("Disk #").strong());
                                    ui.label(metadata.get("disk_number").map_or("", |v| truncate(v, 20)));
                                    ui.end_row();
                                    ui.separator();
                                    ui.separator();
                                    ui.end_row();
                                    ui.label(egui::RichText::new("Image type").strong());
                                    ui.label(
                                        self.floppy_dialog_last_type
                                            .map_or("", |i| i.as_friendly_str()),
                                    );
                                    ui.end_row();
                                    ui.label(egui::RichText::new("Floppy type").strong());
                                    ui.label(img.get_type().to_string());
                                    ui.end_row();
                                    ui.label(egui::RichText::new("Tracks (RF/F/B/S)").strong());
                                    ui.label(format!(
                                        "{}/{}/{}/{}",
                                        img.count_original_track_type(OriginalTrackType::RawFlux),
                                        img.count_original_track_type(OriginalTrackType::Flux),
                                        img.count_original_track_type(OriginalTrackType::Bitstream),
                                        img.count_original_track_type(OriginalTrackType::Sector),
                                    ));
                                    ui.end_row();
                                });
                                if img.count_original_track_type(OriginalTrackType::RawFlux) > 0 {
                                    egui::Frame::new()
                                        .fill(egui::Color32::ORANGE)
                                        .inner_margin(egui::Margin::same(10))
                                        .outer_margin(egui::Margin::same(5))
                                        .stroke(egui::Stroke::new(2.0, egui::Color32::RED))
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new(
                                                    "This is a raw flux image format, which is not designed for emulator use.\n\nSnow will load it, but you may encounter issues. It is recommended to convert it to a resolved flux format first (for example: MOOF).",
                                                )
                                                    .strong()
                                                    .color(egui::Color32::BLACK),
                                            );
                                        });
                                }
                            }

                            // A save uses neither checkbox. A file that shows nothing may still
                            // load, such as a raw image shorter than a disk.
                            if matches!(self.floppy_dialog_target, FloppyDialogTarget::Load(..))
                                && last.as_ref().is_some_and(|d| d.is_file())
                            {
                                ui.separator();
                                // A disk with flux tracks is write-protected: Snow can't write
                                // them
                                let protected = self
                                    .floppy_dialog_last_image
                                    .as_ref()
                                    .is_some_and(|img| img.get_write_protect());
                                Self::floppy_wp_checkbox(ui, &mut self.floppy_dialog_wp, protected);
                                let possible = !self.floppy_dialog_wp
                                    && !protected
                                    && last.as_ref().is_some_and(|d| {
                                        Self::floppy_writeback_possible_cached(
                                            &mut self.floppy_dialog_wb_possible,
                                            d.as_path(),
                                        )
                                    });
                                Self::draw_floppy_wb_checkbox(ui, &mut self.floppy_dialog_wb, possible);
                            }
                        }
                    }
                    FloppyImages::Files { .. } => {
                        Self::floppy_wp_checkbox(ui, &mut self.floppy_dialog_wp, !writable);
                        if writable {
                            let possible = !self.floppy_dialog_wp
                                && dia
                                    .selected_entry()
                                    .is_some_and(|d| {
                                        Self::floppy_writeback_possible_cached(
                                            &mut self.floppy_dialog_wb_possible,
                                            d.as_path(),
                                        )
                                    });
                            Self::draw_floppy_wb_checkbox(ui, &mut self.floppy_dialog_wb, possible);
                        }
                    }
                });
            if let Some(path) = dialog.take_picked() {
                picked = Some((path, dialog.mode(), dialog.storage_mut().clone()));
            }
            self.ui_active &= *dialog.state() != egui_file_dialog::DialogState::Open;
        }
        if images == FloppyImages::Mac
            && last.clone().map(|d: DirectoryEntry| d.to_path_buf())
                != self.floppy_dialog_last.clone().map(|d| d.to_path_buf())
        {
            let _ = self.floppy_dialog_side_update(last);
        }
        if let Some((path, mode, storage)) = picked {
            match mode {
                DialogMode::PickFile => {
                    let FloppyDialogTarget::Load(bus, slot) = &self.floppy_dialog_target else {
                        unreachable!()
                    };
                    let wp = self.floppy_dialog_wp;
                    // Ticked, writeback is on; else the settings decide
                    let writeback = if self.floppy_dialog_wb {
                        WritebackRequest::On
                    } else {
                        WritebackRequest::Settings
                    };
                    let (bus, slot) = (bus.clone(), slot.clone());
                    self.request_load_floppy(&bus, &slot, &path, images, wp, writeback);
                }
                // The emulator picks the format from the extension, or says why it can't
                DialogMode::SaveFile => {
                    match self.floppy_dialog_target {
                        FloppyDialogTarget::Load(..) => unreachable!(),
                        FloppyDialogTarget::SaveAs(id) => self.emu.save_floppy(id, &path),
                        FloppyDialogTarget::SaveCopy(id) => self.emu.save_floppy_copy(id, &path),
                    }
                    self.settings.add_recent_floppy_image(images, &path);
                }
                _ => unreachable!(),
            }

            self.settings.fd_floppy = storage;
            self.settings.save();
        }

        // HDD image picker dialog
        // To load a disk for the parallel port of a Lisa, it has the size limit checkbox
        if self.hdd_dialog_target.0 == bus_id::LISA_PARALLEL
            && matches!(self.hdd_dialog.mode(), DialogMode::PickFile)
        {
            self.hdd_dialog
                .update_with_right_panel_ui(ctx, frame, &mut |ui, _| {
                    lisa_disk_limit_checkbox(ui, &mut self.lisa_disk_dialog_limit);
                });
        } else {
            self.hdd_dialog.update(ctx, frame);
        }
        if let Some(path) = self.hdd_dialog.take_picked() {
            match self.hdd_dialog.mode() {
                DialogMode::PickFile => {
                    let (bus, slot) = self.hdd_dialog_target.clone();
                    // An HD20 takes a volume image; a SCSI disk doesn't
                    if bus == bus_id::SCSI
                        && let Some(s) = crate::util::mac::hdd_sanitycheck(&path)
                    {
                        self.toasts.add(
                            Toast::default()
                                .text(s)
                                .options(ToastOptions::default())
                                .kind(ToastKind::Warning),
                        );
                    }
                    let full_size = bus == bus_id::LISA_PARALLEL && !self.lisa_disk_dialog_limit;
                    if !full_size {
                        self.warn_lisa_disk_size(&bus, &path);
                    }
                    if self.emu.device_status(&bus, &slot).is_some() {
                        // A disk that takes another image
                        self.emu.load_hard_disk(&bus, &slot, &path);
                    } else {
                        let config = HardDiskConfig {
                            media: Some(path),
                            full_size,
                            ..Default::default()
                        };
                        self.attach_hdd(&bus, &slot, config);
                    }
                }
                DialogMode::SaveFile => {
                    let (bus, slot) = &self.hdd_dialog_target;
                    self.emu.branch_disk(bus, slot, &path);
                }
                _ => unreachable!(),
            }

            self.settings.fd_hdd = self.hdd_dialog.storage_mut().clone();
            self.settings.save();
        }
        self.ui_active &= *self.hdd_dialog.state() != egui_file_dialog::DialogState::Open;

        // CD-ROM image picker dialog
        self.cdrom_dialog.update(ctx, frame);
        if let Some(path) = self.cdrom_dialog.take_picked() {
            self.emu.scsi_load_cdrom(self.cdrom_dialog_idx, &path);
            self.settings.add_recent_cd_image(&path);

            self.settings.fd_cdrom = self.cdrom_dialog.storage_mut().clone();
            self.settings.save();
        }
        self.ui_active &= *self.cdrom_dialog.state() != egui_file_dialog::DialogState::Open;

        // CD-ROM image creation dialog
        self.cdrom_files_dialog.update(ctx, frame);
        if let Some(paths) = self.cdrom_files_dialog.take_picked_multiple() {
            match Self::create_temp_iso(&paths) {
                Ok(isofn) => {
                    log::info!("Created temporary ISO {}", isofn.display());
                    self.emu.scsi_load_cdrom(self.cdrom_dialog_idx, &isofn);
                    self.temp_files.push(isofn);
                }
                Err(e) => {
                    self.show_error(&format!("Error creating image: {:?}", e));
                }
            }

            self.settings.fd_cdrom_files = self.cdrom_files_dialog.storage_mut().clone();
            self.settings.save();
        }
        self.ui_active &= *self.cdrom_files_dialog.state() != egui_file_dialog::DialogState::Open;

        // CD-ROM "Toolbox managed" folder picker dialog
        self.cdrom_folder_dialog.update(ctx, frame);
        if let Some(path) = self.cdrom_folder_dialog.take_picked() {
            self.emu
                .scsi_attach_cdrom_folder(self.cdrom_dialog_idx, path);

            self.settings.fd_cdrom_folder = self.cdrom_folder_dialog.storage_mut().clone();
            self.settings.save();
        }
        self.ui_active &= *self.cdrom_folder_dialog.state() != egui_file_dialog::DialogState::Open;

        // Shared directory picker dialog
        self.shared_dir_dialog.update(ctx, frame);
        if let Some(path) = self.shared_dir_dialog.take_picked() {
            self.workspace.set_shared_dir(Some(&path));
            self.emu.set_shared_dir(Some(path));

            self.settings.fd_shared_dir = self.shared_dir_dialog.storage_mut().clone();
            self.settings.save();
        }

        self.ui_active &= *self.shared_dir_dialog.state() != egui_file_dialog::DialogState::Open;

        // AppleTalk file server shared directory picker dialog
        #[cfg(feature = "afp_server")]
        {
            self.afp_dir_dialog.update(ctx, frame);
            if let Some(path) = self.afp_dir_dialog.take_picked() {
                self.workspace.set_afp_shared_dir(Some(&path));
                // Apply to the running server only when it is enabled
                if matches!(
                    &self.workspace.serial_bridges[1],
                    Some(SerialBridgeConfig::AppleTalk { .. })
                ) {
                    self.apply_afp_bridge();
                }

                self.settings.fd_afp_dir = self.afp_dir_dialog.storage_mut().clone();
                self.settings.save();
            }

            self.ui_active &= *self.afp_dir_dialog.state() != egui_file_dialog::DialogState::Open;
        }

        // Pcap capture dialog
        #[cfg(feature = "ethernet")]
        {
            self.pcap_capture_dialog.update(ctx, frame);
            if let Some(path) = self.pcap_capture_dialog.take_picked() {
                self.emu.start_ethernet_capture(
                    &self.pcap_capture_dialog_target.0,
                    &self.pcap_capture_dialog_target.1,
                    path,
                );
            }
            self.ui_active &=
                *self.pcap_capture_dialog.state() != egui_file_dialog::DialogState::Open;
        }

        // Workspace picker dialog
        self.workspace_dialog.update(ctx, frame);
        if let Some(mut path) = self.workspace_dialog.take_picked() {
            if path.exists() && !path.is_file() {
                self.show_error(&format!(
                    "Selected path is not a file: {}",
                    path.to_string_lossy()
                ));
            } else {
                self.workspace_file = Some(path.clone());
                self.workspace_dialog.config_mut().initial_directory =
                    path.parent().unwrap().to_owned();
                self.workspace_dialog.config_mut().default_file_name =
                    path.file_name().unwrap().to_string_lossy().to_string();

                if self.workspace_dialog.mode() == egui_file_dialog::DialogMode::SaveFile {
                    // 'Save workspace' / 'Save workspace as...'

                    // Add the extension if the user neglected to add the correct one.
                    // Also see https://github.com/fluxxcode/egui-file-dialog/issues/138
                    if !path
                        .extension()
                        .unwrap_or_default()
                        .eq_ignore_ascii_case("snoww")
                    {
                        let mut osstr = path.into_os_string();
                        osstr.push(".snoww");
                        path = osstr.into();
                    }
                    self.save_workspace(&path);
                    self.settings.add_recent_workspace(&path);
                } else {
                    // 'Load workspace...'
                    self.load_workspace(Some(&path));
                }

                self.update_titlebar(ctx);
            }

            self.settings.fd_workspace = self.workspace_dialog.storage_mut().clone();
            self.settings.save();
        }
        self.ui_active &= *self.workspace_dialog.state() != egui_file_dialog::DialogState::Open;

        // Record input dialog
        self.record_dialog.update(ctx, frame);
        if let Some(path) = self.record_dialog.take_picked() {
            if path.exists() && !path.is_file() {
                self.show_error(&format!(
                    "Selected path is not a file: {}",
                    path.to_string_lossy()
                ));
            }
            if self.record_dialog.mode() == egui_file_dialog::DialogMode::SaveFile {
                self.emu.record_input(&path);
            } else if let Err(e) = self.emu.replay_input(&path) {
                self.show_error(&e);
            }

            self.settings.fd_record = self.record_dialog.storage_mut().clone();
            self.settings.save();
        }
        self.ui_active &= *self.record_dialog.state() != egui_file_dialog::DialogState::Open;

        // State file picker dialog
        let mut last = None;
        self.state_dialog
            .update_with_right_panel_ui(ctx, frame, &mut |ui, dia| {
                if dia.selected_entry().is_some() {
                    last = dia.selected_entry().cloned();
                    if let Some(header) = &self.state_dialog_last_header {
                        let version_warning = header.snow_version.to_string() != snow_core::build_version();
                        egui::Grid::new("state_dialog_metadata").show(ui, |ui| {
                            ui.label(egui::RichText::new("Model").strong());
                            ui.label(header.model.to_string());
                            ui.end_row();
                            ui.label(egui::RichText::new("Date/time").strong());
                            ui.label(
                                header
                                    .timestamp
                                    .to_string()
                                    .parse::<chrono::DateTime<chrono::FixedOffset>>()
                                    .map(|d| d.to_rfc2822())
                                    .unwrap_or_default(),
                            );
                            ui.end_row();
                            ui.label(egui::RichText::new("Snow version").strong());
                            ui.label(egui::RichText::new(header.snow_version.to_string()).color(
                                if version_warning {
                                    egui::Color32::RED
                                } else {
                                    egui::Color32::PLACEHOLDER
                                }
                            ));
                            ui.end_row();
                        });
                        if version_warning {
                            egui::Frame::new().fill(egui::Color32::ORANGE)
                                .inner_margin(egui::Margin::same(10))
                                .outer_margin(egui::Margin::same(5))
                                .stroke(egui::Stroke::new(2.0, egui::Color32::RED))
                                .show(ui, |ui| {
                                    ui.label(egui::RichText::new("This save state is created by a different version of Snow.\n\nThis is incompatible and unsupported.\nExpect problems!").strong().color(egui::Color32::BLACK));
                                });
                        }
                        ui.separator();
                        ui.add(
                            egui::Image::from_texture(&self.state_dialog_screenshot)
                                .max_width(250.0),
                        );
                    }
                }
            });
        if last.clone().map(|d| d.to_path_buf())
            != self.state_dialog_last.clone().map(|d| d.to_path_buf())
        {
            let _ = self.state_dialog_side_update(ctx, last);
        }
        if let Some(path) = self.state_dialog.take_picked() {
            if self.state_dialog.mode() == egui_file_dialog::DialogMode::SaveFile {
                self.emu
                    .save_state(&path, self.displays[0].screenshot().ok());
            } else {
                self.load_statefile(path);
            }

            self.settings.fd_state = self.state_dialog.storage_mut().clone();
            self.settings.save();
        }
        self.ui_active &= *self.state_dialog.state() != egui_file_dialog::DialogState::Open;

        // Actual UI
        let mut central_panel = egui::CentralPanel::default();
        if self.is_ui_hidden() {
            // Remove margins from the window edges
            central_panel = central_panel.frame(egui::Frame::default().inner_margin(0.0));
        }
        central_panel.show(ctx, |ui| {
            if !self.ui_active {
                // Deactivate UI if a modal is showing
                ui.disable();
            }

            if !self.is_ui_hidden() {
                self.draw_menubar(ctx, ui);
                ui.separator();
                self.draw_toolbar(ctx, ui);
                ui.separator();
            }

            // Framebuffer display
            let multi_display = self.displays.len() > 1;
            if !self.is_ui_hidden() && self.workspace.framebuffer_mode == FramebufferMode::Detached
            {
                // Render framebuffer in a floating window
                persistent_window_s!(self, "Display", [800.0, 600.0])
                    .resizable(true)
                    .show(ctx, |ui| {
                        ui.vertical_centered(|ui| {
                            if multi_display {
                                self.draw_arranged(ui, false, false);
                            } else {
                                self.displays[0].draw(ui, true);
                            }
                            // Consume drag events on the framebuffer to prevent window dragging
                            ui.interact(
                                ui.min_rect(),
                                ui.id().with("fb_drag_blocker"),
                                egui::Sense::drag(),
                            );
                        });
                        //ui.allocate_space(ui.available_size());
                    });
            } else {
                // Render framebuffer inline on the background
                let response = ui.scope_builder(
                    egui::UiBuilder::new()
                        .layout(egui::Layout::top_down(egui::Align::Center))
                        .sense(egui::Sense::click()),
                    |ui| {
                        // Align framebuffer vertically. Several displays align themselves.
                        if !multi_display && self.is_ui_hidden() {
                            const GUEST_ASPECT_RATIO: f32 = 4.0 / 3.0;
                            let host_aspect_ratio = ui.available_width() / ui.available_height();

                            if host_aspect_ratio < GUEST_ASPECT_RATIO {
                                let screen_height = 3.0 * ui.available_width() / 4.0;
                                let padding_height = (ui.available_height() - screen_height) / 2.0;

                                if padding_height > 0.0 {
                                    ui.allocate_space(egui::Vec2::from([1.0, padding_height]));
                                }
                            }
                        } else if !multi_display
                            && self.workspace.framebuffer_mode == FramebufferMode::Centered
                        {
                            let padding_height =
                                (ui.available_height() - self.displays[0].max_height()) / 2.0;
                            if padding_height > 0.0 {
                                ui.allocate_space(egui::Vec2::from([1.0, padding_height]));
                            }
                        }

                        let ui_hidden = self.is_ui_hidden();
                        if multi_display {
                            let center = ui_hidden
                                || self.workspace.framebuffer_mode == FramebufferMode::Centered;
                            self.draw_arranged(ui, ui_hidden, center);
                        } else {
                            self.displays[0].draw(ui, ui_hidden);
                        }
                        if ui_hidden {
                            // To fill the screen with hitbox for the context menu
                            ui.allocate_space(ui.available_size());
                        }
                    },
                );
                if self.is_ui_hidden() {
                    response.response.context_menu(|ui| {
                        // Show the mouse cursor so the user can interact with the menu
                        self.ui_active = false;

                        ui.set_min_width(Self::SUBMENU_WIDTH);
                        if self.in_fullscreen && ui.button("Exit fullscreen").clicked() {
                            self.exit_fullscreen(ctx);
                        }
                        if self.in_zen_mode && ui.button("Exit Zen mode").clicked() {
                            self.exit_zen_mode();
                        }
                        if ui.button("Take screenshot").clicked() {
                            self.screenshot();
                        }
                        ui.separator();
                        self.draw_menu_floppies(ui);
                        for slot in self.emu.scsi_slots().unwrap_or_default() {
                            if matches!(slot.status, Some(FunctionStatus::Cdrom(_))) {
                                self.draw_scsi_target_menu(ui, &slot, false);
                            }
                        }
                        ui.separator();
                        let mut ff = self.ff_on;
                        if ui.checkbox(&mut ff, "Fast-forward").clicked() {
                            self.toggle_ff();
                        }
                        if ui.button("Reset machine").clicked() {
                            self.emu.reset();
                            if self.settings.run_on_reset {
                                self.emu.run();
                            }
                        }
                    });
                }
            }

            // Draw snowflakes behind the dialogs
            self.draw_snowflakes(ui);

            // Debugger views
            self.update_memory_notifiers();
            if self.emu.is_initialized() && !self.is_ui_hidden() {
                persistent_window!(self, "Disassembly")
                    .resizable([true, true])
                    .open(&mut self.workspace.disassembly_open)
                    .show(ctx, |ui| {
                        ui.horizontal_top(|ui| {
                            self.disassembly
                                .draw(ui, &self.emu, self.workspace.disassembly_labels);
                        });
                    });

                persistent_window_s!(self, "Registers", [300.0, 1000.0])
                    .resizable([true, true])
                    .open(&mut self.workspace.registers_open)
                    .show(ctx, |ui| {
                        ui.horizontal_top(|ui| {
                            self.registers.draw(
                                ui,
                                self.emu.get_model().unwrap().cpu_type(),
                                self.emu.has_pmmu(),
                            );
                        });
                    });
                if let Some((reg, value)) = self.registers.take_edited_register() {
                    self.emu.write_register(reg, value);
                }

                persistent_window_s!(self, "Breakpoints", [300.0, 200.0])
                    .resizable([true, true])
                    .open(&mut self.workspace.breakpoints_open)
                    .show(ctx, |ui| {
                        ui.horizontal_top(|ui| {
                            self.breakpoints.draw(ui, &self.emu);
                        });
                    });
                if let Some(a) = self.breakpoints.take_added_bp() {
                    self.emu.toggle_breakpoint(a);
                }

                persistent_window_s!(self, "Memory", [300.0, 200.0])
                    .resizable([true, true])
                    .open(&mut self.workspace.memory_open)
                    .show(ctx, |ui| {
                        self.memory
                            .draw(ui, frame, &self.settings, self.emu.get_ram_size());
                    });
                if let Some((addr, value, physical)) = self.memory.take_edited() {
                    self.emu.write_memory(addr, vec![value], physical);
                }
                if let Some((needle, start, view)) = self.memory.take_search_request() {
                    self.emu.memory_search(needle, start, view);
                }
                if let Some(export) = self.memory.take_export_request() {
                    self.emu
                        .memory_export(export.path, export.start, export.len, export.view);
                }

                persistent_window_s!(self, "Watchpoints", [800.0, 300.0])
                    .resizable([true, true])
                    .open(&mut self.workspace.watchpoints_open)
                    .show(ctx, |ui| {
                        self.watchpoints.draw(ui, self.emu.get_cycles());
                    });
                if let Some(edited_value) = self.watchpoints.take_edited() {
                    self.emu.write_memory(
                        edited_value.address,
                        edited_value.data,
                        edited_value.physical,
                    );
                }

                persistent_window_s!(self, "Instruction history", [800.0, 300.0])
                    .resizable([true, true])
                    .open(&mut self.workspace.instruction_history_open)
                    .show(ctx, |ui| {
                        self.instruction_history.draw(
                            ui,
                            frame,
                            &self.settings,
                            self.emu.get_history(),
                        );
                    });
                if self.workspace.instruction_history_open != self.emu.is_history_enabled() {
                    self.emu
                        .enable_history(self.workspace.instruction_history_open)
                        .unwrap();
                }

                persistent_window_s!(self, "System trap history", [800.0, 300.0])
                    .resizable([true, true])
                    .open(&mut self.workspace.systrap_history_open)
                    .show(ctx, |ui| {
                        self.systrap_history
                            .draw(ui, self.emu.get_systrap_history());
                    });
                if self.workspace.systrap_history_open != self.emu.is_systrap_history_enabled() {
                    self.emu
                        .enable_systrap_history(self.workspace.systrap_history_open)
                        .unwrap();
                }

                persistent_window_s!(self, "Peripherals", [400.0, 800.0])
                    .resizable([true, true])
                    .open(&mut self.workspace.peripheral_debug_open)
                    .show(ctx, |ui| {
                        PeripheralsWidget::new().draw(ui, self.emu.get_peripheral_debug());
                    });
                if self.workspace.peripheral_debug_open != self.emu.is_peripheral_debug_enabled() {
                    self.emu
                        .enable_peripheral_debug(self.workspace.peripheral_debug_open)
                        .unwrap();
                }

                persistent_window_s!(self, "Terminal - Channel A (modem)", [600.0, 300.0])
                    .resizable([true, true])
                    .open(&mut self.workspace.terminal_open[0])
                    .show(ctx, |ui| {
                        self.terminal[0].draw(ui);
                    });
                if let Some(data) = self.terminal[0].pop_tx() {
                    self.emu
                        .scc_push_rx(snow_core::mac::scc::SccCh::A, data)
                        .unwrap();
                }
                if let Some(data) = self.emu.scc_take_tx(snow_core::mac::scc::SccCh::A) {
                    self.terminal[0].push_rx(&data);
                }

                persistent_window_s!(self, "Terminal - Channel B (printer)", [600.0, 300.0])
                    .resizable([true, true])
                    .open(&mut self.workspace.terminal_open[1])
                    .show(ctx, |ui| {
                        self.terminal[1].draw(ui);
                    });
                if let Some(data) = self.terminal[1].pop_tx() {
                    self.emu
                        .scc_push_rx(snow_core::mac::scc::SccCh::B, data)
                        .unwrap();
                }
                if let Some(data) = self.emu.scc_take_tx(snow_core::mac::scc::SccCh::B) {
                    self.terminal[1].push_rx(&data);
                }
            }
        });

        // Confine the host cursor to the window while the mouse is grabbed
        self.update_mouse_grab(ctx);

        // Hide mouse over framebuffer
        // When using 'on_hover_and_drag_cursor' on the widget, the cursor still shows when the
        // mouse button is down, which is why this is done here.
        // Note that with capture enabled the cursor stays visible until the mouse is
        // grabbed, so it is clear that clicking is what hands the mouse to the machine.
        if self.ui_active && self.emu.is_running() && self.mouse_input_active(ctx) {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        } else if self.ui_active
            && self.emu.is_running()
            && ctx
                .pointer_latest_pos()
                .and_then(|p| self.get_machine_mouse_pos(p))
                .is_some_and(|(display, _)| !self.display_in_use(display))
        {
            // A display that the guest doesn't use takes no input from the absolute mouse
            ctx.set_cursor_icon(egui::CursorIcon::NotAllowed);
        }

        // Re-render to keep the display updating, but cap the repaint interval so the
        // render thread cannot run away. request_repaint_after bounds the rate; the cap
        // depends on visibility because a window without a live drawable (occluded/⌘H/
        // display asleep) makes every buffer flush expensive, so even ~120 fps there
        // saturates a core. When occluded we throttle to ~5 fps; otherwise we cap at
        // ~120 fps, which is enough for the OS to keep a visible window at the display's
        // refresh rate while still bounding an unpaced (e.g. minimized) window.
        if self.occluded {
            ctx.request_repaint_after(Duration::from_millis(200));
        } else {
            ctx.request_repaint_after(Duration::from_micros(8_333));
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if ctx.wants_keyboard_input() || !self.ui_active {
            return;
        }

        let was_grabbed = self.mouse_grabbed;
        let mut machine_right_click = false;

        for event in &raw_input.events {
            match event {
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    pressed,
                    pos,
                    ..
                } => {
                    if *pressed {
                        if !self.mouse_grabbed
                            && self.can_grab_mouse()
                            && (self.get_machine_mouse_pos(*pos).is_some() || self.in_fullscreen)
                        {
                            // Clicking the framebuffer grabs the mouse.
                            // The click that enters capture mode is not passed
                            // to the emulator.
                            self.grab_mouse(ctx);
                        } else if self.mouse_input_active(ctx) {
                            self.mouse_button_down = true;
                            self.emu.update_mouse_button(true);
                            self.on_user_input();
                        }
                    } else if self.mouse_button_down {
                        // Only release the machine's button if it was pressed down by us,
                        // and always do so, even if the mouse has since left the
                        // framebuffer or the grab was dropped. Otherwise the button would
                        // be stuck down.
                        self.mouse_button_down = false;
                        self.emu.update_mouse_button(false);
                        self.on_user_input();
                    }
                }
                egui::Event::PointerButton {
                    button: egui::PointerButton::Secondary,
                    pressed: true,
                    modifiers,
                    ..
                } if self.machine_has_right_button()
                    && !modifiers.ctrl
                    && self.mouse_input_active(ctx) =>
                {
                    self.mouse_right_button_down = true;
                    machine_right_click = true;
                    self.emu.update_mouse_right_button(true);
                    self.on_user_input();
                }
                egui::Event::PointerButton {
                    button: egui::PointerButton::Secondary,
                    pressed: false,
                    ..
                } if self.mouse_right_button_down => {
                    // As for the primary button
                    self.mouse_right_button_down = false;
                    machine_right_click = true;
                    self.emu.update_mouse_right_button(false);
                    self.on_user_input();
                }
                egui::Event::PointerButton {
                    button: egui::PointerButton::Secondary,
                    pressed: true,
                    ..
                } if self.mouse_grabbed => {
                    self.release_mouse_grab();
                }
                egui::Event::MouseMoved(rel_p) => {
                    if !self.mouse_input_active(ctx) {
                        continue;
                    }

                    // Event with relative motion, but 'optional' according to egui docs
                    let relpos = if self.in_fullscreen {
                        // In fullscreen mode, do not scale the mouse as the pointer cannot leave
                        // the viewport.
                        egui::Pos2 {
                            x: rel_p.x,
                            y: rel_p.y,
                        }
                    } else {
                        egui::Pos2 {
                            x: (rel_p.x / self.displays[0].scale) * 2.0,
                            y: (rel_p.y / self.displays[0].scale) * 2.0,
                        }
                    };
                    let relpos = self.apply_mouse_speed(relpos);

                    let abs_p = if self.mouse_grabbed {
                        None
                    } else {
                        ctx.pointer_latest_pos()
                            .and_then(|p| self.get_machine_mouse_pos(p))
                    };
                    self.emu.update_mouse(abs_p, &relpos);
                    self.on_user_input();
                }
                egui::Event::PointerMoved(pos) => {
                    if !self.mouse_input_active(ctx) {
                        continue;
                    }

                    // No relative motion in this event
                    if let Some(abs_p) = self.get_machine_mouse_pos(*pos) {
                        // Cursor is within framebuffer view area
                        self.emu.update_mouse(Some(abs_p), &egui::Pos2::default());
                        self.on_user_input();
                    }
                }
                egui::Event::WindowFocused(false) => {
                    self.emu.release_all_inputs();
                    self.mouse_button_down = false;
                    self.mouse_right_button_down = false;
                    self.release_mouse_grab();
                }
                _ => (),
            }
        }

        if machine_right_click {
            // Keep the context menu of fullscreen and Zen mode closed
            raw_input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::PointerButton {
                        button: egui::PointerButton::Secondary,
                        ..
                    }
                )
            });
        }

        if was_grabbed {
            // While the mouse is grabbed the pointer belongs to the machine, so keep egui
            // from reacting to it.
            raw_input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::PointerMoved(_)
                        | egui::Event::MouseMoved(_)
                        | egui::Event::PointerButton {
                            button: egui::PointerButton::Primary,
                            ..
                        }
                )
            });
        }
    }
}

impl Drop for SnowGui {
    fn drop(&mut self) {
        // The emulator saves the floppies when it ends
        self.emu.deinit();

        for f in &self.temp_files {
            if !f.exists() {
                continue;
            }

            if let Err(e) = std::fs::remove_file(f) {
                log::error!("Cannot delete temp file {}: {:?}", f.display(), e);
            } else {
                log::info!("Deleted temp file {}", f.display());
            }
        }
    }
}
