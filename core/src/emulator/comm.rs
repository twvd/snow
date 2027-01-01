//! Communication between emulator and frontend

use serde::{Deserialize, Serialize};
use snow_floppy::FloppyType;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::bus::Address;
use crate::cpu_m68k::bus::InspectView;
use crate::cpu_m68k::cpu::{HistoryEntry, SystrapHistoryEntry};
use crate::cpu_m68k::regs::{Register, RegisterFile};
use crate::debuggable::DebuggableProperties;
use crate::devices::floppy_manager::{FloppyAccessMode, KeptFloppy};
use crate::devices::{Bus, DeviceConfig, EthernetLinkType, FunctionStatus, NatConfig};
use crate::emulator::MouseMode;
use crate::keymap::KeyEvent;
use crate::mac::MacModel;
use crate::mac::maclc::pds_iie::GamePort;
use crate::mac::scc::SccCh;
use crate::mac::serial_bridge::{SerialBridgeConfig, SerialBridgeStatus};
use crate::tickable::Ticks;

pub use crate::cpu_m68k::cpu::{Breakpoint, BusBreakpoint};
use crate::renderer::AudioProvider;

pub type EmulatorCommandSender = crossbeam_channel::Sender<EmulatorCommand>;
pub type EmulatorEventReceiver = crossbeam_channel::Receiver<EmulatorEvent>;

pub type InputRecording = Vec<(Ticks, EmulatorCommand)>;

/// A command/event that can be sent to the emulator
#[derive(Serialize, Deserialize, Clone)]
pub enum EmulatorCommand {
    /// The soft power button of a Lisa
    LisaOnOffButton,
    Quit,
    /// Sets the joystick and buttons on the Apple IIe card's game port.
    SetIieGamePort(GamePort),
    // The commands below name a slot by the id of its bus and the id of the slot
    /// Adds a device to the machine: see `Emulator::add_device()`
    AddDevice(DeviceConfig),
    /// Removes the device in a slot
    RemoveDevice(String, String),
    /// Loads the image in a file in the drive in a slot: a floppy drive, a CD-ROM drive, or a
    /// hard disk that takes another image while the machine runs. The last argument asks for
    /// the image to be write-protected, for a floppy drive that can write.
    LoadMedia(String, String, PathBuf, bool),
    /// Loads the image in a file in the floppy drive in a slot, with this access mode
    LoadFloppy(String, String, PathBuf, FloppyAccessMode),
    /// Ejects the disk of the drive in a slot, or takes the image out of a hard disk that can't
    /// be removed while the machine runs
    EjectMedia(String, String),
    /// Puts a blank disk of this type in the floppy drive in a slot
    InsertBlankFloppy(String, String, FloppyType),
    /// Loads a floppy image built into the frontend, such as the BlueSCSI Toolbox disk, in
    /// the floppy drive in a slot. The last argument asks for the disk to be write-protected.
    #[serde(skip)]
    LoadFloppyBytes(String, String, Vec<u8>, bool),
    /// Saves the floppy disk with this number to this file, which becomes its file. The disk is
    /// in a drive, or out of it: kept, or the last ejected disk of a drive.
    SaveFloppy(u32, PathBuf),
    /// Saves a copy of the floppy disk with this number to this file. Out of a drive, a disk
    /// with no file becomes the disk of this file.
    SaveFloppyCopy(u32, PathBuf),
    /// Puts the disk last ejected from the floppy drive in a slot back in it
    ReinsertFloppy(String, String),
    /// Puts the kept disk with this number in the floppy drive in a slot, with this access mode
    InsertKeptFloppy(String, String, u32, FloppyAccessMode),
    /// Writes the kept disk with this number to its image file
    WriteKeptFloppy(u32),
    /// Writes the disk of the floppy drive in a slot to its image file
    WriteFloppy(String, String),
    /// Drops the kept disk with this number, and its writes
    ForgetKeptFloppy(u32),
    /// Drops every kept disk, and its writes
    ForgetAllKeptFloppies,
    /// Toggle automatic writeback for a floppy drive.
    /// Parameters: bus id, slot id, enabled
    SetFloppyWriteback(String, String, bool),
    /// Makes the disk of the floppy drive in a slot turn faster or slower, by this many RPM
    SetFloppyRpmAdjustment(String, String, i32),
    /// Makes the hard disk in a slot carry on from a copy of its image, in this file
    BranchDisk(String, String, PathBuf),
    /// Changes the name the SCSI hard disk in a slot reports. None: the default name.
    SetScsiName(String, String, Option<String>),
    /// Sets `HardDiskConfig::full_size` of the hard disk in a slot
    HardDiskSetFullSize(String, String, bool),
    /// Gives the CD-ROM drive in a slot a folder of disc images
    CdromSetFolder(String, String, PathBuf),
    EthernetSetLink(String, String, EthernetLinkType),
    /// Gives the Ethernet adapter in a slot a new random address
    EthernetNewAddress(String, String),
    /// Gives the Ethernet adapter in a slot this address
    EthernetSetAddress(String, String, [u8; 6]),
    /// Gives the machine's NAT gateway another network. The adapters on a NAT link move to it,
    /// and their connections drop.
    SetNatConfig(NatConfig),
    EthernetStartCapture(String, String, PathBuf),
    EthernetStopCapture(String, String),
    /// A position on one of the displays of the machine, in its pixels. `display` is the
    /// index of the display in the list that the frontend was given.
    MouseUpdateAbsolute {
        x: u16,
        y: u16,
        #[serde(default)]
        display: usize,
    },
    MouseUpdateRelative {
        relx: i16,
        rely: i16,
        btn: Option<bool>,
    },
    Run,
    Stop,
    Reset,
    Step,
    StepOut,
    StepOver,
    ToggleBreakpoint(Breakpoint),
    /// Writes memory, at physical addresses if `phys`, else logical ones
    InspectWrite {
        addr: Address,
        data: Vec<u8>,
        phys: bool,
    },
    /// Sets or replaces the notifier with this id, see [`MemoryNotifierRange`]
    MemoryNotifierSet(u32, MemoryNotifierRange),
    MemoryNotifierRemove(u32),
    /// Reads the text of the guest's clipboard: answered by
    /// [`EmulatorEvent::ScrapText`]
    ReadScrapText,
    /// Looks for bytes from an address on: answered by
    /// [`EmulatorEvent::MemorySearchResult`]
    MemorySearch {
        start: Address,
        needle: Vec<u8>,
        view: InspectView,
    },
    /// Writes a range of memory to a file, with zeros for what can't be read
    MemoryExport {
        path: PathBuf,
        start: Address,
        len: usize,
        view: InspectView,
    },
    KeyEvent(KeyEvent),
    ReleaseAllInputs,
    CpuSetPC(u32),
    #[serde(skip)]
    SetSpeed(EmulatorSpeed),
    SetOverclock(Option<u64>),
    /// Makes a data cache flush also clear the instruction cache (68040)
    SetCacheFlushWorkaround(bool),
    /// Makes a user-mode PFLUSH flush the ATCs (68040)
    SetVmPflushWorkaround(bool),
    ProgKey,
    #[serde(skip)]
    WriteRegister(Register, u32),
    StartRecordingInput,
    EndRecordingInput,
    ReplayInputRecording(InputRecording, bool),
    SetInstructionHistory(bool),
    SetPeripheralDebug(bool),
    SccReceiveData(SccCh, Vec<u8>),
    SetSystrapHistory(bool),
    SetSharedDir(Option<PathBuf>),
    /// Gives the folder for the pages of every printer whose Config names none
    SetDefaultPrintDir(PathBuf),
    #[cfg(feature = "savestates")]
    SaveState(PathBuf, Option<Vec<u8>>),
    SetDebugFramebuffers(bool),
    /// Seeds the floppy noise (weak bits) RNG for deterministic behaviour.
    /// `None` reverts to non-deterministic randomness.
    SetFloppyWeakBitsSeed(Option<u64>),
    #[serde(skip)]
    SerialBridgeEnable(SccCh, SerialBridgeConfig),
    SerialBridgeDisable(SccCh),
    SetMouseMode(MouseMode),
    #[serde(skip)]
    ReplaceAudioProvider(Arc<Mutex<dyn AudioProvider>>),
}

/// Emulator speed tweak
#[derive(Debug, Copy, Clone, strum::Display, PartialEq, Serialize, Deserialize)]
pub enum EmulatorSpeed {
    /// Actual speed accurate to the real hardware
    Accurate,
    /// Actual speed when sound is played, otherwise uncapped
    Dynamic,
    /// Uncapped at all times, sound disabled
    Uncapped,
    /// Sync to 60 fps video, sound disabled
    Video,
    /// Fast-forward capped at a maximum speedup multiplier, sound disabled
    FastForward(f64),
}

/// Structure with general emulator status
#[derive(Debug)]
pub struct EmulatorStatus {
    pub regs: RegisterFile,
    pub running: bool,
    pub breakpoints: Vec<Breakpoint>,
    pub cycles: Ticks,

    pub model: MacModel,
    pub has_pmmu: bool,
    pub speed: EmulatorSpeed,
    /// Size of the RAM
    pub ram_size: usize,
    pub effective_speed: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EthernetCaptureStatus {
    pub active: bool,
    pub filename: Option<PathBuf>,
    pub packet_count: usize,
    pub error: Option<String>,
}

/// A friendly message ready for display to a user
#[derive(Debug)]
pub enum UserMessageType {
    Success,
    Notice,
    Warning,
    Error,
}

/// A range of memory that the frontend wants to be told about when what it holds
/// changes
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryNotifierRange {
    pub addr: Address,
    pub len: u32,
    pub view: InspectView,
    /// Starts at the PC, not at `addr`. Moves with the status updates.
    pub follow_pc: bool,
}

/// A status message/event received from the emulator
#[derive(strum::Display)]
pub enum EmulatorEvent {
    Status(Box<EmulatorStatus>),
    UserMessage(UserMessageType, String),
    /// The guest or the user ejected the disk of the floppy drive in a slot: its title. The
    /// emulator keeps the disk, which the frontend can put back or save.
    FloppyEjected(String, String, String),
    /// The disks the floppy manager keeps for their writes, when the list changes
    KeptFloppies(Vec<KeptFloppy>),
    /// The buses of the machine, their slots and the devices in them. Sent when the machine is
    /// made, and again when a device is added, removed or gets another Config. The statuses
    /// received before it are those of the list before it.
    Buses(Arc<Vec<Bus>>),
    /// The status of the device in a slot, by the ids of its bus and of the slot, when it
    /// differs from the last one sent
    DeviceStatus(String, String, Option<FunctionStatus>),
    /// What a notifier's range holds, when it has changed. None for what can't
    /// be read.
    MemoryNotify {
        id: u32,
        addr: Address,
        data: Vec<Option<u8>>,
    },
    MemorySearchResult(Option<Address>),
    /// The text of the guest's clipboard, if it has any
    ScrapText(Option<String>),
    RecordedInput(InputRecording),
    InstructionHistory(Vec<HistoryEntry>),
    PeripheralDebug(DebuggableProperties),
    SccTransmitData(SccCh, Vec<u8>),
    SystrapHistory(Vec<SystrapHistoryEntry>),
    /// Serial bridge status update
    SerialBridgeStatus(SccCh, Option<SerialBridgeStatus>),
    /// The Apple IIe Card came to the front (true) or left it
    IieInFront(bool),
    /// Where the guest puts the displays of a machine that has several, when that changes
    Screens(Vec<GuestScreen>),
}

/// Where the guest puts one of the displays of the machine on its desktop
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestScreen {
    /// The index of the display in the list that the frontend was given
    pub display: usize,
    /// Its bounds in the guest's global coordinates, where the top left of the main screen is
    /// (0, 0)
    pub left: i16,
    pub top: i16,
    pub right: i16,
    pub bottom: i16,
    /// It has the menu bar
    pub main: bool,
    /// The guest uses it: until then, the pointer can't go there
    pub active: bool,
}
