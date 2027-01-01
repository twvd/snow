//! The emulator's device code
//!
//! It runs the frontend's commands on the devices of the machine. A device is reached by the
//! ids of its bus and of its slot: through the bus operations of its bus, then through its own
//! device operations. See docs/misc/device-model.md.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use log::*;

use super::Emulator;
use super::comm::EmulatorEvent;
use crate::debuggable::{DebuggableProperties, DebuggableProperty};
#[cfg(feature = "printer")]
use crate::devices::PrinterConfig;
use crate::devices::floppy_manager::{FloppyAccessMode, FloppyManager};
#[cfg(feature = "ethernet")]
use crate::devices::format_mac;
use crate::devices::{
    Bus, BusKind, BusOps, CdromConfig, Device, DeviceConfig, DeviceModel, DisplayHandle,
    EthernetFunction, FloppyFunction, FloppyInfo, FunctionConfig, FunctionInfo, FunctionMut,
    FunctionStatus, HardDiskConfig, Slot, bus_id, device_configs, models_for, new_ethernet_address,
};
use crate::mac::scsi::disk_image::DiskImage;

/// What the debugger shows of the status of a device: one line per field
fn status_properties(status: &FunctionStatus) -> DebuggableProperties {
    use crate::debuggable::*;
    use crate::{dbgprop_bool, dbgprop_string, dbgprop_udec};

    let path = |path: &Option<PathBuf>| match path {
        Some(path) => path.display().to_string(),
        None => "None".to_string(),
    };
    match status {
        FunctionStatus::Floppy(floppy) => {
            let disk = if floppy.ejected {
                "None".to_string()
            } else {
                floppy.title.clone()
            };
            vec![
                dbgprop_string!("Disk", disk),
                dbgprop_bool!("Unsaved writes", floppy.dirty),
                dbgprop_bool!("Write-back", floppy.writeback_enabled),
            ]
        }
        FunctionStatus::HardDisk(disk) => vec![
            dbgprop_string!("Image", path(&disk.media)),
            dbgprop_udec!("Capacity", disk.capacity),
        ],
        FunctionStatus::Cdrom(cdrom) => vec![
            dbgprop_string!("Image", path(&cdrom.image)),
            dbgprop_string!("Folder", path(&cdrom.folder)),
        ],
        FunctionStatus::Ethernet(ethernet) => {
            let capture = match &ethernet.capture {
                Some(capture) if capture.active => format!(
                    "{} ({} packets)",
                    path(&capture.filename),
                    capture.packet_count
                ),
                _ => "Off".to_string(),
            };
            vec![
                dbgprop_string!("Link", format!("{:?}", ethernet.link)),
                dbgprop_string!("Capture", capture),
            ]
        }
        FunctionStatus::Printer(printer) => {
            vec![dbgprop_string!(
                "Folder",
                printer.output_dir.display().to_string()
            )]
        }
        FunctionStatus::Display(display) => {
            vec![dbgprop_bool!("Connected", display.connected)]
        }
        FunctionStatus::AppleIIeCard | FunctionStatus::GenericAdapter => vec![],
    }
}

/// The slots of a list of buses that hold a floppy drive
fn floppy_slots(buses: &[Bus]) -> impl Iterator<Item = (&Bus, &Slot)> {
    buses
        .iter()
        .flat_map(|bus| bus.slots.iter().map(move |slot| (bus, slot)))
        .filter(|(_, slot)| {
            slot.device
                .as_ref()
                .is_some_and(|d| matches!(d.model.info().function, FunctionInfo::Floppy(_)))
        })
}

impl Emulator {
    /// The bus with this id: one of the Mac model's, which the machine gives, or one that a
    /// device of the machine adds, which that device gives
    pub(super) fn bus_ops(&mut self, id: &str) -> Option<&mut dyn BusOps> {
        if self.model.buses().iter().any(|bus| bus.id == id) {
            return self.config.bus_ops(id);
        }
        let (bus, slot, index) = self
            .added_buses()
            .into_iter()
            .find(|(added, _, _, _)| added.id == id)
            .map(|(_, bus, slot, index)| (bus, slot, index))?;
        let device = self.config.bus_ops(&bus)?.device(&slot)?;
        device.extra_buses().into_iter().nth(index)
    }

    /// The buses that devices in the slots of the Mac model's buses add, as the Apple IIe Card
    /// adds its disk port: each with the ids of the bus and of the slot of the device that adds
    /// it, and its place in the device's `ModelInfo::buses`
    fn added_buses(&mut self) -> Vec<(Bus, String, String, usize)> {
        let mut added = vec![];
        for bus in self.model.buses() {
            let Some(ops) = self.config.bus_ops(&bus.id) else {
                continue;
            };
            for slot in bus.slots {
                let Some(device) = ops.device(&slot.id) else {
                    continue;
                };
                for (index, extra) in device.info().buses.iter().enumerate() {
                    added.push((
                        extra.bus(&bus.id, &slot.id),
                        bus.id.clone(),
                        slot.id.clone(),
                        index,
                    ));
                }
            }
        }
        added
    }

    /// The device in a slot, seen through its function
    pub(super) fn device_function(&mut self, bus: &str, slot: &str) -> Result<FunctionMut<'_>> {
        let device = self
            .bus_ops(bus)
            .context("This machine has no such bus")?
            .device(slot)
            .context("There is no device in this slot")?;
        Ok(device.function())
    }

    /// Gives every Ethernet adapter of the machine its NAT gateway
    #[cfg(feature = "ethernet")]
    pub(super) fn share_nat(&mut self) {
        let nat = self.nat.clone();
        for bus in self.buses() {
            for slot in &bus.slots {
                if let Ok(FunctionMut::Ethernet(ethernet)) = self.device_function(&bus.id, &slot.id)
                {
                    ethernet.set_shared_nat(nat.clone());
                }
            }
        }
    }

    /// The buses of the machine, their slots and the devices in them, as they are now: the
    /// buses of the Mac model, then those that devices add
    pub fn buses(&mut self) -> Vec<Bus> {
        let mut buses = self.model.buses();
        // A bus that a device adds goes at the end of the list, and is filled in its turn
        let mut index = 0;
        while index < buses.len() {
            let mut added = vec![];
            let bus_id = buses[index].id.clone();
            if let Some(ops) = self.bus_ops(&bus_id) {
                for slot in &mut buses[index].slots {
                    slot.device = ops.device(&slot.id).map(|device| {
                        let info = device.info();
                        added.extend(info.buses.iter().map(|extra| extra.bus(&bus_id, &slot.id)));
                        Device {
                            model: device.info().model,
                            rom: device.rom().map(Path::to_path_buf),
                            function: device.config(),
                            name: device.name(),
                        }
                    });
                }
            }
            buses.extend(added);
            index += 1;
        }
        buses
    }

    /// The debugger's view of the devices of the machine: each bus, each of its slots, and for
    /// the device in a slot its device model, its status and what the device itself shows.
    /// Called at each status update while the debugger shows the peripherals.
    pub(super) fn devices_debug(&mut self) -> DebuggableProperty {
        use crate::debuggable::*;
        use crate::{dbgprop_group, dbgprop_str};

        let mut groups = vec![];
        for bus in self.buses() {
            let mut slots = vec![];
            for slot in &bus.slots {
                let device = self.bus_ops(&bus.id).and_then(|ops| ops.device(&slot.id));
                let Some(device) = device else {
                    slots.push(dbgprop_group!(
                        format!("#{} - (no device)", slot.id),
                        vec![]
                    ));
                    continue;
                };
                let name = device.info().name;
                let mut properties = vec![dbgprop_str!("Device model", name)];
                properties.extend(status_properties(&device.function().status()));
                properties.extend(device.debug_properties());
                slots.push(dbgprop_group!(
                    format!("#{} - {}", slot.id, name),
                    properties
                ));
            }
            groups.push(dbgprop_group!(bus.title.clone(), slots));
        }
        dbgprop_group!("Devices", groups)
    }

    /// Shows a blank screen on every display of the machine: the devices of its buses whose
    /// function is Display. Called when the machine resets or stops.
    pub(super) fn video_blank(&mut self) -> Result<()> {
        for bus in self.buses() {
            for slot in &bus.slots {
                if let Ok(FunctionMut::Display(display)) = self.device_function(&bus.id, &slot.id) {
                    display.blank()?;
                }
            }
        }
        Ok(())
    }

    /// The displays of the machine, for the frontend: one handle per device whose function is
    /// Display and that has something on its connector, in the order of the list of buses.
    /// Called once, when the machine is made or restored from a state.
    pub(super) fn displays(&mut self) -> Vec<DisplayHandle> {
        let mut displays = vec![];
        for bus in self.buses() {
            for slot in &bus.slots {
                let Some(device) = &slot.device else {
                    continue;
                };
                let Ok(FunctionMut::Display(display)) = self.device_function(&bus.id, &slot.id)
                else {
                    continue;
                };
                if !display.status().connected {
                    continue;
                }
                let name = if bus.kind == BusKind::BuiltIn {
                    "Built-in display".to_string()
                } else {
                    format!(
                        "{} slot {}: {}",
                        bus.title,
                        slot.id,
                        device.model.info().name
                    )
                };
                displays.push(DisplayHandle {
                    name,
                    bus: bus.id.clone(),
                    slot: slot.id.clone(),
                    index: 0,
                    receiver: display.frames(),
                });
            }
        }
        displays
    }

    /// The machine, as the list of device configs it can be made from again
    pub fn devices(&mut self) -> Vec<DeviceConfig> {
        device_configs(&self.buses(), self.model)
    }

    /// Sends a new list of buses, and forgets the statuses that were sent: they are those of
    /// the list before it
    pub(super) fn send_buses(&mut self, buses: Vec<Bus>) -> Result<()> {
        self.device_statuses = vec![None; buses.iter().map(|bus| bus.slots.len()).sum()];
        self.buses = Arc::new(buses);
        self.event_sender
            .send(EmulatorEvent::Buses(self.buses.clone()))?;
        Ok(())
    }

    /// Sends the list of buses if it changed, then the status of each device whose status
    /// isn't the one that was sent last. Called at each status update, and while the machine is
    /// paused.
    pub(super) fn devices_update(&mut self) -> Result<()> {
        let buses = self.buses();
        if *self.buses != buses {
            self.send_buses(buses)?;
        }

        let buses = self.buses.clone();
        let slots = buses
            .iter()
            .flat_map(|bus| bus.slots.iter().map(move |slot| (bus, slot)));
        for (index, (bus, slot)) in slots.enumerate() {
            let mut status = match self.device_function(&bus.id, &slot.id) {
                Ok(function) => Some(function.status()),
                Err(_) => None,
            };
            if let Some(FunctionStatus::Floppy(floppy)) = &mut status {
                floppy.last_ejected = self.floppies.find_last_ejected(&bus.id, &slot.id);
            }
            if self.device_statuses[index] != status {
                self.device_statuses[index] = status.clone();
                self.event_sender.send(EmulatorEvent::DeviceStatus(
                    bus.id.clone(),
                    slot.id.clone(),
                    status,
                ))?;
            }
        }
        Ok(())
    }

    /// What a message to the user calls a slot (see `Bus::slot_label()`)
    pub(super) fn slot_label(&self, bus: &str, slot: &str) -> String {
        match self.buses.iter().find(|b| b.id == bus) {
            Some(bus) => bus.slot_label(slot),
            None => format!("{} #{}", bus, slot),
        }
    }

    pub(super) fn load_media(
        &mut self,
        bus: &str,
        slot: &str,
        path: &Path,
        read_only: bool,
    ) -> Result<()> {
        if self.floppy_in(bus, slot).is_ok() {
            let mode = FloppyAccessMode::from_read_only(read_only);
            return self.load_floppy(bus, slot, path, mode);
        }
        match self.device_function(bus, slot)? {
            FunctionMut::Cdrom(cdrom) => cdrom.load(path),
            FunctionMut::HardDisk(disk) => disk.load(path),
            _ => bail!("This device takes no media"),
        }
    }

    /// Loads the image file `path` in the floppy drive in a slot, with the access `mode`
    pub(super) fn load_floppy(
        &mut self,
        bus: &str,
        slot: &str,
        path: &Path,
        mode: FloppyAccessMode,
    ) -> Result<()> {
        let in_use = self.list_floppies_in_use(Some((bus, slot)));
        self.with_floppy(bus, slot, |floppies, info, drive| {
            floppies.load(info, drive, path, mode, &in_use)
        })?
    }

    pub(super) fn cdrom_set_folder(&mut self, bus: &str, slot: &str, folder: &Path) -> Result<()> {
        match self.device_function(bus, slot)? {
            FunctionMut::Cdrom(cdrom) => cdrom.set_folder(folder),
            _ => bail!("This device isn't a CD-ROM drive"),
        }
    }

    pub(super) fn branch_disk(&mut self, bus: &str, slot: &str, path: &Path) -> Result<()> {
        match self.device_function(bus, slot)? {
            FunctionMut::HardDisk(disk) => disk.branch(path),
            _ => bail!("This device isn't a hard disk"),
        }
    }

    pub(super) fn set_scsi_name(
        &mut self,
        bus: &str,
        slot: &str,
        name: Option<String>,
    ) -> Result<()> {
        match self.device_function(bus, slot)? {
            FunctionMut::HardDisk(disk) => disk.set_scsi_name(name),
            _ => bail!("This device isn't a hard disk"),
        }
    }

    pub(super) fn hard_disk_set_full_size(
        &mut self,
        bus: &str,
        slot: &str,
        full_size: bool,
    ) -> Result<()> {
        match self.device_function(bus, slot)? {
            FunctionMut::HardDisk(disk) => disk.set_full_size(full_size),
            _ => bail!("This device isn't a hard disk"),
        }
    }

    /// The floppy drive in a slot
    pub(super) fn floppy_in(&mut self, bus: &str, slot: &str) -> Result<&mut dyn FloppyFunction> {
        match self.device_function(bus, slot)? {
            FunctionMut::Floppy(floppy) => Ok(floppy),
            _ => bail!("This device isn't a floppy drive"),
        }
    }

    /// Lends the floppy manager, the floppy drive in a slot and what its model can do, to `f`
    pub(super) fn with_floppy<R>(
        &mut self,
        bus: &str,
        slot: &str,
        f: impl FnOnce(&mut FloppyManager, &FloppyInfo, &mut dyn FloppyFunction) -> R,
    ) -> Result<R> {
        // The manager is taken out while the drive is borrowed from the machine, which holds it
        let mut floppies = std::mem::take(&mut self.floppies);
        let result = self
            .get_floppy_with_info(bus, slot)
            .map(|(info, drive)| f(&mut floppies, &info, drive));
        self.floppies = floppies;
        result
    }

    /// Lists the image files of the disks in the floppy drives, but for the drive in the bus and
    /// slot `except`, if any
    pub(super) fn list_floppies_in_use(&mut self, except: Option<(&str, &str)>) -> Vec<PathBuf> {
        let buses = self.buses.clone();
        let mut in_use = vec![];
        for (other_bus, other_slot) in floppy_slots(&buses) {
            if except == Some((other_bus.id.as_str(), other_slot.id.as_str())) {
                continue;
            }
            let Ok((_, drive)) = self.get_floppy_with_info(&other_bus.id, &other_slot.id) else {
                continue;
            };
            let Some(disk) = drive.disk_mut() else {
                continue;
            };
            if let Some(image) = disk.image() {
                in_use.push(image.path().to_path_buf());
            }
        }
        in_use
    }

    /// Has the floppy manager number the next blank disk past those in the drives, which a
    /// restored save state may have put there
    pub(super) fn count_restored_blanks(&mut self, buses: &[Bus]) {
        for (bus, slot) in floppy_slots(buses) {
            let Ok((_, drive)) = self.get_floppy_with_info(&bus.id, &slot.id) else {
                continue;
            };
            if let Some(disk) = drive.disk_mut() {
                let title = disk.title().to_owned();
                self.floppies.count_restored_blank(&title);
            }
        }
    }

    /// The floppy drive in a slot, and what its model can do
    fn get_floppy_with_info(
        &mut self,
        bus: &str,
        slot: &str,
    ) -> Result<(FloppyInfo, &mut dyn FloppyFunction)> {
        let device = self
            .bus_ops(bus)
            .context("This machine has no such bus")?
            .device(slot)
            .context("There is no device in this slot")?;
        let FunctionInfo::Floppy(info) = device.info().function else {
            bail!("This device isn't a floppy drive");
        };
        match device.function() {
            FunctionMut::Floppy(floppy) => Ok((info, floppy)),
            _ => bail!("This device isn't a floppy drive"),
        }
    }

    /// Saves the disk numbered `id` to the image file `path`, wherever the disk is: in a drive,
    /// or out of it, held by the floppy manager. With `copy`, the disk keeps its own file.
    pub(super) fn save_floppy(&mut self, id: u32, path: &Path, copy: bool) -> Result<()> {
        let buses = self.buses.clone();
        for (bus, slot) in floppy_slots(&buses) {
            let Ok(floppy) = self.floppy_in(&bus.id, &slot.id) else {
                continue;
            };
            if floppy.disk_mut().is_none_or(|disk| disk.id() != id) {
                continue;
            }
            let in_use = self.list_floppies_in_use(Some((&bus.id, &slot.id)));
            return self.with_floppy(&bus.id, &slot.id, |floppies, _, drive| {
                if copy {
                    floppies.save_copy(drive, path, &in_use)
                } else {
                    floppies.save_as(drive, path, &in_use)
                }
            })?;
        }
        let in_use = self.list_floppies_in_use(None);
        self.floppies.save_kept(id, path, copy, &in_use)
    }

    /// Tells the user how the save of a floppy disk to the image file `path` went
    pub(super) fn report_floppy_save(&self, result: Result<()>, path: &Path) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        match result {
            Err(e) => self.user_error(&format!("Cannot save file '{}': {:#}", name, e)),
            Ok(()) => self.user_success(&format!("Saved floppy image as '{}'", name)),
        }
    }

    /// Writes the disk of a floppy drive back to the file it came from, if a save is due or
    /// `force` is set, and reports a failed save to the user
    pub(super) fn floppy_write_back(&mut self, bus: &str, slot: &str, force: bool) {
        if let Ok(Err(e)) = self.with_floppy(bus, slot, |floppies, _, drive| {
            floppies.write_back(drive, force)
        }) {
            self.user_error(&format!("{}: {:#}", self.slot_label(bus, slot), e));
        }
    }

    /// Writes back the disks of the floppy drives whose save is due; with `force`, every disk
    /// with unsaved writes and writeback on. Then takes each disk that was ejected since the
    /// last call, written back first if its writeback is on, and tells the frontend, with the
    /// kept disks if they changed. Called after each batch of instructions, while the machine is
    /// paused, at each status update and, with `force`, at quit.
    pub(super) fn update_floppies(&mut self, force: bool) -> Result<()> {
        let buses = self.buses.clone();
        let mut ejected = false;
        for (bus, slot) in floppy_slots(&buses) {
            self.floppy_write_back(&bus.id, &slot.id, force);
            let Ok(Some((title, saved))) =
                self.with_floppy(&bus.id, &slot.id, |floppies, _, drive| {
                    floppies.take_ejected(&bus.id, &slot.id, drive)
                })
            else {
                continue;
            };
            if let Err(e) = saved {
                self.user_error(&format!("{}: {:#}", self.slot_label(&bus.id, &slot.id), e));
            }
            self.event_sender.send(EmulatorEvent::FloppyEjected(
                bus.id.clone(),
                slot.id.clone(),
                title,
            ))?;
            ejected = true;
        }
        // An eject can push a disk into the kept list
        if ejected {
            self.send_kept_floppies()?;
        }
        Ok(())
    }

    /// Tells the frontend the kept disks, if they changed since it was last told. Between
    /// batches, only an eject changes them; a command does too, and the status update that
    /// follows it calls this.
    pub(super) fn send_kept_floppies(&mut self) -> Result<()> {
        let kept = self.floppies.kept();
        if kept != self.kept_floppies_sent {
            self.event_sender
                .send(EmulatorEvent::KeptFloppies(kept.clone()))?;
            self.kept_floppies_sent = kept;
        }
        Ok(())
    }

    /// Ejects the disks with writes that aren't saved: the floppy manager keeps them
    pub(super) fn eject_unsaved_floppies(&mut self) -> Result<()> {
        let buses = self.buses.clone();
        for (bus, slot) in floppy_slots(&buses) {
            if let Ok(floppy) = self.floppy_in(&bus.id, &slot.id)
                && floppy.disk_mut().is_some_and(|disk| disk.dirty())
            {
                floppy.take_out();
            }
        }
        self.update_floppies(false)
    }

    /// Seeds the random bits of every floppy drive
    pub(super) fn seed_weak_bits(&mut self, seed: Option<u64>) {
        let buses = self.buses.clone();
        for (bus, slot) in floppy_slots(&buses) {
            if let Ok(floppy) = self.floppy_in(&bus.id, &slot.id) {
                floppy.seed_weak_bits(seed);
            }
        }
    }

    pub(super) fn eject_media(&mut self, bus: &str, slot: &str) -> Result<()> {
        match self.device_function(bus, slot)? {
            FunctionMut::Floppy(floppy) => {
                floppy.eject();
                Ok(())
            }
            FunctionMut::HardDisk(disk) => disk.unload(),
            _ => bail!("This device has no disk to eject"),
        }
    }

    /// The Ethernet adapter in a slot
    pub(super) fn ethernet_in(
        &mut self,
        bus: &str,
        slot: &str,
    ) -> Result<&mut dyn EthernetFunction> {
        match self.device_function(bus, slot)? {
            FunctionMut::Ethernet(ethernet) => Ok(ethernet),
            _ => bail!("This device isn't an Ethernet adapter"),
        }
    }

    /// Adds a device to the machine, in an empty slot. The device is made by the create
    /// function of its device model, attached, then given its Config with
    /// `configure_device()`. When that part of the Config can't be applied, the device stays and
    /// the error says why.
    ///
    /// A device model that is `fixed`, such as a floppy drive, is refused: the machine only
    /// gets those when it is made.
    pub fn add_device(&mut self, config: &DeviceConfig) -> Result<()> {
        self.add_device_to(config, false)
    }

    /// Adds a device to the machine: one that is being made if `new_machine` is set, which
    /// then takes the device models that are `fixed` too
    pub(super) fn add_device_to(&mut self, config: &DeviceConfig, new_machine: bool) -> Result<()> {
        let mac = self.model;
        // A bus of the Mac model's, or one that a device adds
        let kind = self
            .buses()
            .into_iter()
            .find(|bus| bus.id == config.bus)
            .context("This machine has no such bus")?
            .kind;
        let bus = self
            .bus_ops(&config.bus)
            .context("This machine has no such bus")?;
        if bus.device(&config.slot).is_some() {
            bail!("The slot has a device");
        }
        let model = config.model.context("No device model is given")?;
        let info = model.info();
        if !models_for(kind, mac).any(|m| m.model == model) {
            bail!("{} doesn't fit this bus", info.name);
        }
        if info.fixed && !new_machine {
            bail!("{} can't be added once the machine is made", info.name);
        }
        let create = info
            .create
            .with_context(|| format!("{} can't be added to a machine", info.name))?;
        let config = &self.with_ethernet_address(config, info.function);
        let bus = self
            .bus_ops(&config.bus)
            .context("This machine has no such bus")?;
        bus.attach(&config.slot, create(config)?)?;

        // A CD-ROM drive plays audio CDs on the host's sound output
        let audio_provider = self.audio_provider.clone();
        let function = self.device_function(&config.bus, &config.slot)?;
        if let (FunctionMut::Cdrom(cdrom), Some(provider)) = (function, audio_provider)
            && let Err(e) = cdrom.set_audio_provider(&mut *provider.lock().unwrap())
        {
            error!("Failed setting CD audio provider: {}", e);
        }

        // A printer writes its pages to the default folder, unless its Config names one
        let default_print_dir = self.default_print_dir.clone();
        let function = self.device_function(&config.bus, &config.slot)?;
        if let (FunctionMut::Printer(printer), Some(dir)) = (function, default_print_dir) {
            printer.set_default_dir(&dir);
        }

        // An Ethernet adapter shares the machine's NAT gateway
        #[cfg(feature = "ethernet")]
        {
            let nat = self.nat.clone();
            if let FunctionMut::Ethernet(ethernet) =
                self.device_function(&config.bus, &config.slot)?
            {
                ethernet.set_shared_nat(nat);
            }
        }

        self.configure_device(config)
    }

    /// The Config to make a device from: an Ethernet adapter whose Config has no address gets a
    /// random one with its maker's prefix, which no other adapter of the machine has. So does
    /// one whose address another Snow on this computer uses, as a copy of the workspace has it.
    fn with_ethernet_address(
        &mut self,
        config: &DeviceConfig,
        function: FunctionInfo,
    ) -> DeviceConfig {
        let mut config = config.clone();
        if let (FunctionConfig::Ethernet(ethernet), FunctionInfo::Ethernet(info)) =
            (&mut config.function, function)
        {
            match ethernet.mac {
                None => ethernet.mac = Some(self.free_ethernet_address(info.oui)),
                #[cfg(feature = "ethernet")]
                Some(mac) if !crate::net::address_claim::claim(mac) => {
                    let new = self.free_ethernet_address(info.oui);
                    warn!(
                        "Another Snow uses Ethernet address {}: the adapter has {} instead",
                        format_mac(mac),
                        format_mac(new)
                    );
                    ethernet.mac = Some(new);
                }
                Some(_) => {}
            }
        }
        config
    }

    /// A random address with the maker's prefix `oui`, which no other adapter of the machine
    /// has, nor another Snow on this computer
    fn free_ethernet_address(&mut self, oui: [u8; 3]) -> [u8; 6] {
        let mut taken = vec![];
        for bus in self.buses() {
            for slot in &bus.slots {
                if let Ok(FunctionMut::Ethernet(other)) = self.device_function(&bus.id, &slot.id) {
                    taken.push(other.status().mac);
                }
            }
        }
        loop {
            let mac = new_ethernet_address(oui, &taken);
            #[cfg(feature = "ethernet")]
            if !crate::net::address_claim::claim(mac) {
                taken.push(mac);
                continue;
            }
            return mac;
        }
    }

    /// Gives the Ethernet adapter in a slot a new random address: the one it gets
    #[cfg(feature = "ethernet")]
    pub(super) fn renew_ethernet_address(&mut self, bus: &str, slot: &str) -> Result<[u8; 6]> {
        let device = self
            .bus_ops(bus)
            .context("This machine has no such bus")?
            .device(slot)
            .context("There is no device in this slot")?;
        let FunctionInfo::Ethernet(info) = device.info().function else {
            bail!("The device in this slot is no Ethernet adapter");
        };
        let mac = self.free_ethernet_address(info.oui);
        self.give_ethernet_address(bus, slot, mac)?;
        Ok(mac)
    }

    /// Gives the Ethernet adapter in a slot the address `mac`, which no other adapter of the
    /// machine may have, nor another Snow on this computer. Ok with a warning when the prefix
    /// isn't its maker's: the Mac's driver may refuse it.
    #[cfg(feature = "ethernet")]
    pub(super) fn set_ethernet_address(
        &mut self,
        bus: &str,
        slot: &str,
        mac: [u8; 6],
    ) -> Result<Option<String>> {
        let device = self
            .bus_ops(bus)
            .context("This machine has no such bus")?
            .device(slot)
            .context("There is no device in this slot")?;
        let FunctionInfo::Ethernet(info) = device.info().function else {
            bail!("The device in this slot is no Ethernet adapter");
        };
        if self.ethernet_in(bus, slot)?.status().mac == mac {
            return Ok(None);
        }
        for other_bus in self.buses() {
            for other_slot in &other_bus.slots {
                if let Ok(FunctionMut::Ethernet(other)) =
                    self.device_function(&other_bus.id, &other_slot.id)
                    && other.status().mac == mac
                {
                    bail!(
                        "Another adapter of this machine has the address {}",
                        format_mac(mac)
                    );
                }
            }
        }
        if !crate::net::address_claim::claim(mac) {
            bail!(
                "Another Snow on this computer uses the address {}",
                format_mac(mac)
            );
        }
        self.give_ethernet_address(bus, slot, mac)?;
        Ok((mac[..3] != info.oui).then(|| {
            format!(
                "{} isn't the prefix of this adapter's maker ({:02x}:{:02x}:{:02x}): the Mac's \
                 driver may refuse the address",
                &format_mac(mac)[..8],
                info.oui[0],
                info.oui[1],
                info.oui[2]
            )
        }))
    }

    /// Gives the Ethernet adapter in a slot an address this Snow holds
    #[cfg(feature = "ethernet")]
    fn give_ethernet_address(&mut self, bus: &str, slot: &str, mac: [u8; 6]) -> Result<()> {
        let ethernet = self.ethernet_in(bus, slot)?;
        let old = ethernet.status().mac;
        ethernet.set_mac(mac)?;
        crate::net::address_claim::release(old);
        Ok(())
    }

    /// Gives the device in a slot what a Config can change on a device that exists: the link
    /// of an Ethernet adapter and the folder of a CD-ROM drive. The slot must hold a device of
    /// the Config's device model, if it names one. When that part of the Config can't be
    /// applied, the device stays and the error says why.
    pub(super) fn configure_device(&mut self, config: &DeviceConfig) -> Result<()> {
        let device = self
            .bus_ops(&config.bus)
            .context("This machine has no such bus")?
            .device(&config.slot)
            .context("There is no device in this slot")?;
        if config.model.is_some_and(|m| m != device.info().model) {
            bail!("The slot has another device");
        }
        match (
            self.device_function(&config.bus, &config.slot)?,
            &config.function,
        ) {
            (FunctionMut::Ethernet(ethernet), FunctionConfig::Ethernet(config))
                if ethernet.status().link != config.link =>
            {
                ethernet.set_link(config.link.clone())
            }
            (
                FunctionMut::Cdrom(cdrom),
                FunctionConfig::Cdrom(CdromConfig {
                    folder: Some(folder),
                }),
            ) if cdrom.status().folder.as_ref() != Some(folder) => cdrom.set_folder(folder),
            _ => Ok(()),
        }
    }

    /// Gives every printer of the machine the folder for its pages when its Config names none,
    /// and keeps it for the printers added later
    pub(super) fn set_default_print_dir(&mut self, dir: PathBuf) {
        for bus in self.buses() {
            for slot in &bus.slots {
                if let Ok(FunctionMut::Printer(printer)) = self.device_function(&bus.id, &slot.id) {
                    printer.set_default_dir(&dir);
                }
            }
        }
        self.default_print_dir = Some(dir);
    }

    /// Removes the device in a slot from the machine
    pub fn remove_device(&mut self, bus: &str, slot: &str) -> Result<()> {
        let bus = self.bus_ops(bus).context("This machine has no such bus")?;
        if let Some(device) = bus.device(slot)
            && device.info().fixed
        {
            bail!(
                "{} can't be removed once the machine is made",
                device.info().name
            );
        }
        bus.detach(slot)
    }

    // The helpers by SCSI ID: the id of a SCSI slot is the ID, in decimal

    fn add_scsi_device(
        &mut self,
        scsi_id: usize,
        model: DeviceModel,
        function: FunctionConfig,
    ) -> Result<()> {
        self.add_device(&DeviceConfig {
            bus: bus_id::SCSI.into(),
            slot: scsi_id.to_string(),
            model: Some(model),
            rom: None,
            function,
        })
    }

    /// Attaches a hard disk whose image isn't a file: a disk with no image file, which is then
    /// given `image` as its storage
    pub fn attach_disk_image_at(
        &mut self,
        image: Box<dyn DiskImage>,
        scsi_id: usize,
    ) -> Result<()> {
        self.add_scsi_device(
            scsi_id,
            DeviceModel::ScsiHardDisk,
            FunctionConfig::HardDisk(HardDiskConfig::default()),
        )?;
        match self.device_function(bus_id::SCSI, &scsi_id.to_string())? {
            FunctionMut::HardDisk(disk) => disk.load_image(image),
            _ => bail!("No hard disk at SCSI ID {}", scsi_id),
        }
    }

    pub fn attach_cdrom(&mut self, id: usize) -> Result<()> {
        self.add_scsi_device(
            id,
            DeviceModel::ScsiCdrom,
            FunctionConfig::Cdrom(CdromConfig::default()),
        )?;
        info!("SCSI ID #{}: CD-ROM drive attached", id);
        Ok(())
    }

    pub fn insert_cdrom_image_at(
        &mut self,
        image: Box<dyn DiskImage>,
        scsi_id: usize,
    ) -> Result<()> {
        match self.device_function(bus_id::SCSI, &scsi_id.to_string())? {
            FunctionMut::Cdrom(cdrom) => cdrom.load_image(image),
            _ => bail!("No CD-ROM drive at SCSI ID {}", scsi_id),
        }
    }

    #[cfg(feature = "printer")]
    pub fn attach_printer(&mut self, id: usize, output_dir: PathBuf) -> Result<()> {
        self.add_scsi_device(
            id,
            DeviceModel::LaserWriterIISC,
            FunctionConfig::Printer(PrinterConfig {
                output_dir: Some(output_dir),
            }),
        )?;
        info!("SCSI ID #{}: LaserWriter IISC printer attached", id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::devices::{CdromStatus, DisplayConfig, DisplayStatus, FunctionStatus, built_in};
    #[cfg(feature = "ethernet")]
    use crate::devices::{EthernetConfig, EthernetLinkType};
    use crate::emulator::MachineConfig;
    use crate::emulator::comm::EmulatorEvent;
    use crate::mac::{MacModel, MacMonitor};

    /// A Macintosh Plus, which has a SCSI bus
    fn plus() -> Emulator {
        make(MacModel::Plus, vec![]).unwrap()
    }

    /// A machine made from a list of devices, all of which it must take
    fn make(model: MacModel, devices: Vec<DeviceConfig>) -> Result<Emulator> {
        let rom = vec![0; 1024 * 1024];
        let (emu, _, refused) = Emulator::new(&MachineConfig::new(&rom, model), devices)?;
        assert_eq!(refused, []);
        Ok(emu)
    }

    fn scsi(slot: &str, model: Option<DeviceModel>, function: FunctionConfig) -> DeviceConfig {
        DeviceConfig {
            bus: bus_id::SCSI.into(),
            slot: slot.into(),
            model,
            rom: None,
            function,
        }
    }

    fn cdrom(slot: &str, folder: Option<&Path>) -> DeviceConfig {
        scsi(
            slot,
            Some(DeviceModel::ScsiCdrom),
            FunctionConfig::Cdrom(CdromConfig {
                folder: folder.map(Path::to_path_buf),
            }),
        )
    }

    /// The device in a slot, as the list of buses has it
    #[cfg(feature = "ethernet")]
    fn device_in(emu: &mut Emulator, bus: &str, slot: &str) -> Option<Device> {
        let buses = emu.buses();
        let bus = buses.iter().find(|b| b.id == bus).unwrap();
        let slot = bus.slots.iter().find(|s| s.id == slot).unwrap();
        slot.device.clone()
    }

    fn status(emu: &mut Emulator, slot: &str) -> FunctionStatus {
        emu.device_function(bus_id::SCSI, slot).unwrap().status()
    }

    /// A folder of its own for a test, removed when the test is done
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};

            // Two tests may ask for a folder of the same name at the same time
            static COUNT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "snow_devices_{}_{}_{}",
                name,
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str, size: usize) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, vec![0; size]).unwrap();
            path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The device config of a video card in a NuBus slot
    fn video_card(
        slot: &str,
        model: DeviceModel,
        rom: Option<&Path>,
        monitor: Option<MacMonitor>,
    ) -> DeviceConfig {
        DeviceConfig {
            bus: bus_id::NUBUS.into(),
            slot: slot.into(),
            model: Some(model),
            rom: rom.map(Path::to_path_buf),
            function: FunctionConfig::Display(DisplayConfig {
                monitor,
                vram_size: None,
            }),
        }
    }

    /// The device configs that a machine of these tests needs to have a screen, with `rom` as
    /// the ROM file of its video: the video of an SE/30, and an 8-24 card in the first slot of
    /// a Macintosh II.
    fn video_configs(model: MacModel, rom: &Path) -> Vec<DeviceConfig> {
        match model {
            MacModel::SE30 => vec![DeviceConfig {
                bus: bus_id::BUILT_IN.into(),
                slot: built_in::VIDEO.into(),
                model: Some(DeviceModel::SE30Video),
                rom: Some(rom.to_path_buf()),
                function: FunctionConfig::Display(DisplayConfig::default()),
            }],
            MacModel::MacII | MacModel::MacIIFDHD | MacModel::MacIIx | MacModel::MacIIcx => {
                vec![video_card(
                    "9",
                    DeviceModel::DisplayCard824,
                    Some(rom),
                    None,
                )]
            }
            // An address for its built-in Ethernet, which would otherwise get a random one
            #[cfg(feature = "ethernet")]
            MacModel::Quadra700 | MacModel::Quadra800 => {
                vec![crate::mac::ethernet::built_in::test_config()]
            }
            _ => vec![],
        }
    }

    /// A machine of each Mac model, with what it needs to have a screen
    fn machine(model: MacModel) -> Emulator {
        let dir = TestDir::new("machine");
        let rom = dir.file("video.rom", 0);
        make(model, video_configs(model, &rom)).unwrap()
    }

    /// The device events sent since the last call: lists of buses, and the statuses of the
    /// SCSI bus by slot id
    fn device_events(emu: &Emulator) -> (usize, Vec<(String, Option<FunctionStatus>)>) {
        let mut lists = 0;
        let mut statuses = vec![];
        for event in emu.event_recv.try_iter() {
            match event {
                EmulatorEvent::Buses(_) => lists += 1,
                EmulatorEvent::DeviceStatus(bus, slot, status) if bus == bus_id::SCSI => {
                    statuses.push((slot, status));
                }
                _ => (),
            }
        }
        (lists, statuses)
    }

    #[test]
    fn every_bus_of_a_mac_model_is_one_of_its_machine() {
        use strum::IntoEnumIterator;

        let dir = TestDir::new("buses");
        let rom = dir.file("video.rom", 0);
        for model in MacModel::iter() {
            // An SE/30 of these tests has the ROM file of its video, and a Macintosh II a
            // video card in its first slot
            let devices = video_configs(model, &rom);
            let mut emu = make(model, devices.clone()).unwrap();
            let mut buses = model.buses();
            for config in &devices {
                let bus = buses.iter_mut().find(|b| b.id == config.bus).unwrap();
                let slot = bus.slots.iter_mut().find(|s| s.id == config.slot).unwrap();
                slot.device = Some(Device {
                    model: config.model.unwrap(),
                    rom: config.rom.clone(),
                    function: config.function.clone(),
                    // The built-in Ethernet has a name for the menus
                    name: (config.slot == built_in::ETHERNET).then(|| "Built-in Ethernet".into()),
                });
            }
            for bus in &buses {
                let ops = emu
                    .config
                    .bus_ops(&bus.id)
                    .unwrap_or_else(|| panic!("{model} has no {} bus", bus.id));
                for slot in &bus.slots {
                    match &slot.device {
                        // The device the Mac model has there
                        Some(device) => {
                            let model = ops.device(&slot.id).unwrap().info().model;
                            assert_eq!(model, device.model);
                        }
                        // An empty slot of the bus, not one the bus doesn't know
                        None => {
                            assert!(ops.device(&slot.id).is_none());
                            assert!(ops.detach(&slot.id).is_err());
                        }
                    }
                }
            }
            assert_eq!(emu.buses(), buses);
            assert_eq!(emu.devices(), devices);
        }
    }

    /// A machine with a monitor and a VRAM size chosen for its video: its built-in video, or
    /// the card of a Macintosh II
    fn machine_with_video(
        model: MacModel,
        monitor: Option<MacMonitor>,
        vram_size: Option<usize>,
    ) -> Result<Emulator> {
        let dir = TestDir::new("video");
        let rom = dir.file("video.rom", 0);
        let video = match model {
            MacModel::MacII => video_card("9", DeviceModel::DisplayCard824, Some(&rom), monitor),
            // The video the Mac model has, whichever device model that is
            _ => DeviceConfig {
                bus: bus_id::BUILT_IN.into(),
                slot: built_in::VIDEO.into(),
                model: None,
                rom: None,
                function: FunctionConfig::Display(DisplayConfig { monitor, vram_size }),
            },
        };
        make(model, vec![video])
    }

    /// A device config of the Built-in bus is given to the device the machine has there, with
    /// `configure_device()`, as `Emulator::new()` does
    #[test]
    fn a_built_in_device_is_configured() {
        let mut emu = make(MacModel::LC, vec![]).unwrap();
        let mut video = DeviceConfig {
            bus: bus_id::BUILT_IN.into(),
            slot: built_in::VIDEO.into(),
            model: None,
            rom: None,
            function: FunctionConfig::Display(DisplayConfig::default()),
        };
        emu.configure_device(&video).unwrap();
        video.model = Some(DeviceModel::SonoraVideo);
        assert!(emu.configure_device(&video).is_err());
    }

    #[test]
    fn a_built_in_video_is_reported_with_what_was_chosen() {
        let video = |model, monitor, vram_size| DeviceConfig {
            bus: bus_id::BUILT_IN.into(),
            slot: built_in::VIDEO.into(),
            model: Some(model),
            rom: None,
            function: FunctionConfig::Display(DisplayConfig { monitor, vram_size }),
        };
        let cases = [
            (MacModel::LC, DeviceModel::V8Video, 256 * 1024),
            (MacModel::LCIII, DeviceModel::SonoraVideo, 512 * 1024),
            (MacModel::LC475, DeviceModel::MemcJrVideo, 512 * 1024),
            (MacModel::Quadra800, DeviceModel::DjMemcVideo, 512 * 1024),
        ];
        for (mac, model, vram_size) in cases {
            let monitor = Some(MacMonitor::RGB12);
            let mut emu = machine_with_video(mac, monitor, Some(vram_size)).unwrap();
            let mut devices = emu.devices();
            // The built-in Ethernet of a Quadra is reported too, with the random address it got
            devices.retain(|c| c.slot != built_in::ETHERNET);
            assert_eq!(devices, [video(model, monitor, Some(vram_size))], "{mac}");
            let status = emu
                .device_function(bus_id::BUILT_IN, built_in::VIDEO)
                .unwrap()
                .status();
            assert_eq!(
                status,
                FunctionStatus::Display(DisplayStatus { connected: true })
            );
        }

        // The Quadra 700 has one size of VRAM
        let monitor = Some(MacMonitor::RGB16);
        let mut emu = machine_with_video(MacModel::Quadra700, monitor, None).unwrap();
        let mut devices = emu.devices();
        devices.retain(|c| c.slot != built_in::ETHERNET);
        assert_eq!(devices, [video(DeviceModel::DafbVideo, monitor, None)]);

        // With nothing chosen, the video is the one the Mac model has: it isn't reported
        let mut emu = machine_with_video(MacModel::LC, None, None).unwrap();
        assert_eq!(emu.devices(), []);
    }

    #[test]
    fn the_debugger_sees_the_devices_in_their_slots() {
        use crate::debuggable::DebuggablePropertyValue;

        /// The entries of a group, by name
        fn entries(group: &DebuggableProperty) -> Vec<(&str, &DebuggableProperty)> {
            let DebuggablePropertyValue::Nested(entries) = group.value() else {
                panic!("{} isn't a group", group.name());
            };
            entries.iter().map(|entry| (entry.name(), entry)).collect()
        }

        let mut emu = plus();
        emu.add_device(&cdrom("3", None)).unwrap();
        let devices = emu.devices_debug();
        assert_eq!(devices.name(), "Devices");

        // One group per bus, by its title, in the order of the list of buses
        let buses = entries(&devices);
        let titles: Vec<_> = buses.iter().map(|(title, _)| *title).collect();
        assert_eq!(titles, ["Floppy", "SCSI", "HD20", "Built-in"]);

        // One entry per slot, empty or with its device
        let scsi = entries(buses[1].1);
        assert_eq!(scsi.len(), 7);
        assert_eq!(scsi[0].0, "#0 - (no device)");
        assert_eq!(scsi[3].0, "#3 - CD-ROM drive");
        // The device model, then the status
        let drive: Vec<_> = entries(scsi[3].1).iter().map(|(name, _)| *name).collect();
        assert_eq!(drive, ["Device model", "Image", "Folder"]);

        // And then what the device shows of itself
        let floppy = entries(buses[0].1);
        assert_eq!(floppy[0].0, "#1 - 800K drive");
        let drive: Vec<_> = entries(floppy[0].1).iter().map(|(name, _)| *name).collect();
        assert_eq!(
            drive[..5],
            [
                "Device model",
                "Disk",
                "Unsaved writes",
                "Write-back",
                "Type"
            ]
        );
        let video = entries(buses[3].1);
        assert_eq!(video[0].0, "#video - Built-in video");
    }

    #[test]
    fn a_machine_with_no_screen_is_refused() {
        // The only video of a Macintosh II is its card
        assert!(machine_with_video(MacModel::MacII, Some(MacMonitor::RGB12), None).is_ok());
        let none = machine_with_video(MacModel::MacII, Some(MacMonitor::NoMonitor), None);
        let error = none.err().unwrap().to_string();
        assert!(error.contains("no screen"), "{error}");

        // So is one with no card, and the device config that couldn't be used is in the error
        assert!(make(MacModel::MacII, vec![]).is_err());
        let no_file = video_card(
            "9",
            DeviceModel::DisplayCard824,
            Some(Path::new("no such file")),
            None,
        );
        let error = make(MacModel::MacII, vec![no_file]).err().unwrap();
        let error = error.to_string();
        assert!(error.contains("no screen"), "{error}");
        assert!(error.contains("NuBus #9: Cannot read"), "{error}");

        // An SE/30 needs the ROM file of its video
        let error = make(MacModel::SE30, vec![]).err().unwrap().to_string();
        assert!(error.contains("needs its ROM file"), "{error}");
    }

    #[test]
    fn a_machine_is_made_from_a_list_of_devices() {
        use strum::IntoEnumIterator;

        let dir = TestDir::new("list");
        let rom = dir.file("video.rom", 0);
        for model in MacModel::iter() {
            let machine_rom = vec![0; 1024 * 1024];
            let machine = MachineConfig::new(&machine_rom, model);

            // With what it needs for a screen and nothing else, the machine has one display
            let mut devices = video_configs(model, &rom);
            let (mut emu, displays, refused) = Emulator::new(&machine, devices.clone()).unwrap();
            assert_eq!(refused, []);
            assert_eq!(displays.len(), 1, "{model}");
            let display = &displays[0];
            match model {
                MacModel::MacII | MacModel::MacIIFDHD | MacModel::MacIIx | MacModel::MacIIcx => {
                    assert_eq!(display.name, "NuBus slot 9: Macintosh Display Card 8-24");
                    assert_eq!(
                        (display.bus.as_str(), display.slot.as_str()),
                        ("NuBus", "9")
                    );
                }
                _ => {
                    assert_eq!(display.name, "Built-in display");
                    assert_eq!(display.bus, bus_id::BUILT_IN);
                    assert_eq!(display.slot, built_in::VIDEO);
                }
            }
            assert_eq!(emu.devices(), devices);

            // With devices of its buses, it reports the list it was made from, and a machine
            // made from that list reports the same
            if model.has_scsi() {
                devices.push(cdrom("3", None));
            }
            // A Mac with 400K drives takes an 800K drive
            let drive = model.buses()[0].slots[0].device.as_ref().unwrap().model;
            if drive == DeviceModel::Mac400KDrive {
                devices.push(DeviceConfig {
                    bus: bus_id::SWIM.into(),
                    slot: "1".into(),
                    model: Some(DeviceModel::Mac800KPwmDrive),
                    rom: None,
                    function: FunctionConfig::Floppy,
                });
            }
            let mut emu = make(model, devices.clone()).unwrap();
            let reported = emu.devices();
            assert_eq!(reported.len(), devices.len(), "{model}");
            for config in &devices {
                assert!(reported.contains(config), "{model}: {config:?}");
            }
            assert_eq!(make(model, reported.clone()).unwrap().devices(), reported);
        }
    }

    #[test]
    fn a_video_card_in_each_slot_is_a_display() {
        let dir = TestDir::new("cards");
        let rom = dir.file("video.rom", 0);
        let rom = Some(rom.as_path());
        let machine_rom = vec![0; 1024 * 1024];
        let machine = MachineConfig::new(&machine_rom, MacModel::MacII);

        // The displays are in the order of the slots, whatever the order of the list, and a
        // card with nothing on its connector isn't one
        let devices = vec![
            video_card("B", DeviceModel::MacIIVideoCard, rom, None),
            video_card(
                "A",
                DeviceModel::DisplayCard824,
                rom,
                Some(MacMonitor::NoMonitor),
            ),
            video_card("9", DeviceModel::DisplayCard824, rom, None),
        ];
        let (_, displays, refused) = Emulator::new(&machine, devices).unwrap();
        assert_eq!(refused, []);
        let names: Vec<_> = displays.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "NuBus slot 9: Macintosh Display Card 8-24",
                "NuBus slot B: Macintosh II Video Card (Toby)"
            ]
        );
        assert!(displays.iter().all(|d| d.index == 0));
    }

    #[test]
    fn a_quadra_takes_a_video_card_next_to_its_video() {
        let dir = TestDir::new("quadra");
        let rom = dir.file("video.rom", 0);
        let card = |slot| video_card(slot, DeviceModel::DisplayCard824, Some(&rom), None);
        let built_in = |monitor| DeviceConfig {
            bus: bus_id::BUILT_IN.into(),
            slot: built_in::VIDEO.into(),
            model: None,
            rom: None,
            function: FunctionConfig::Display(DisplayConfig {
                monitor,
                vram_size: None,
            }),
        };
        let machine_rom = vec![0; 1024 * 1024];
        let names = |displays: &[DisplayHandle]| -> Vec<String> {
            displays.iter().map(|d| d.name.clone()).collect()
        };

        let cases = [
            (MacModel::Quadra700, "D", 0xD),
            (MacModel::Quadra800, "C", 0xC),
        ];
        for (model, slot, number) in cases {
            let machine = MachineConfig::new(&machine_rom, model);

            // The built-in video is the first display, the card the second
            let (emu, displays, refused) = Emulator::new(&machine, vec![card(slot)]).unwrap();
            assert_eq!(refused, []);
            let card_name = format!("NuBus slot {}: Macintosh Display Card 8-24", slot);
            assert_eq!(names(&displays), ["Built-in display", card_name.as_str()]);
            // The guest knows the built-in video as slot 0, and the card by its slot number
            assert_eq!(emu.display_from_Mac_AuxDCE(0, 0x80), Some(0));
            assert_eq!(emu.display_from_Mac_AuxDCE(number, 0x80), Some(1));
            assert_eq!(emu.display_from_Mac_AuxDCE(0xE, 0x80), None);

            // With nothing on the connector of the built-in video, the card is the screen
            let none = built_in(Some(MacMonitor::NoMonitor));
            let devices = vec![none.clone(), card(slot)];
            let (mut emu, displays, _) = Emulator::new(&machine, devices).unwrap();
            assert_eq!(names(&displays), [card_name.as_str()]);
            assert_eq!(emu.display_from_Mac_AuxDCE(0, 0x80), None);
            assert_eq!(emu.display_from_Mac_AuxDCE(number, 0x80), Some(0));
            assert_eq!(
                emu.device_function(bus_id::BUILT_IN, built_in::VIDEO)
                    .unwrap()
                    .status(),
                FunctionStatus::Display(DisplayStatus { connected: false })
            );
            // And without a card, the machine has no screen
            assert!(Emulator::new(&machine, vec![none]).is_err());

            // A slot that the machine doesn't have takes no card
            let (_, _, refused) = Emulator::new(&machine, vec![card("9")]).unwrap();
            assert_eq!(refused.len(), 1);
        }
    }

    #[test]
    fn the_screens_of_the_guest_are_matched_to_the_displays() {
        use crate::bus::Address;
        use crate::emulator::EmulatorConfig;
        use crate::emulator::comm::GuestScreen;

        fn write_long(emu: &mut Emulator, addr: Address, value: u32) {
            let config = &mut emu.config;
            config.cpu_inspect_write_word(addr, (value >> 16) as u16, false);
            config.cpu_inspect_write_word(addr + 2, value as u16, false);
        }

        /// A screen in the guest's list: the GDevice record at `gd` with its handle just
        /// before it, and the device control entry of its driver
        fn write_screen(
            emu: &mut Emulator,
            gd: Address,
            unit: u16,
            dctl_slot: u8,
            flags: u16,
            rect: [u16; 4],
            next: Address,
        ) {
            const UNIT_TABLE: Address = 0x2000;
            let dce = 0x3000 + 0x100 * Address::from(unit);
            write_long(emu, UNIT_TABLE + 4 * Address::from(unit), dce - 4);
            write_long(emu, dce - 4, dce);
            emu.config.cpu_inspect_write(dce + 40, dctl_slot, false);
            emu.config.cpu_inspect_write(dce + 41, 0x80, false);

            write_long(emu, gd - 4, gd);
            // gdRefNum: the reference number of the driver of a unit is -(unit + 1)
            emu.config.cpu_inspect_write_word(gd, !unit, false);
            emu.config.cpu_inspect_write_word(gd + 20, flags, false);
            write_long(emu, gd + 30, next);
            for (i, value) in rect.into_iter().enumerate() {
                let addr = gd + 34 + 2 * i as Address;
                emu.config.cpu_inspect_write_word(addr, value, false);
            }
        }

        let dir = TestDir::new("screens");
        let rom = dir.file("video.rom", 0);
        let rom = Some(rom.as_path());
        let devices = vec![
            video_card("9", DeviceModel::DisplayCard824, rom, None),
            video_card("B", DeviceModel::MacIIVideoCard, rom, None),
        ];
        let mut emu = make(MacModel::MacII, devices).unwrap();
        let EmulatorConfig::MacII(cpu) = &mut emu.config else {
            panic!("A Macintosh II has a 68020");
        };
        cpu.bus.macii_mut().end_overlay();
        assert!(emu.screens_wanted());

        // The guest has its main screen on the card of slot $B, and a screen it doesn't use
        // yet on the card of slot $9, to the right. Both are screens (bit 13 of gdFlags), and
        // the first is active (bit 15).
        const SCREEN: u16 = 1 << 13;
        const ACTIVE: u16 = 1 << 15;
        emu.config.cpu_inspect_write(0x0CB2, 1, false);
        write_long(&mut emu, 0x011C, 0x2000);
        write_long(&mut emu, 0x08A8, 0x4000 - 4);
        write_long(&mut emu, 0x08A4, 0x4000 - 4);
        let main = [0, 0, 480, 640];
        write_screen(&mut emu, 0x4000, 5, 0xB, SCREEN | ACTIVE, main, 0x4100 - 4);
        let other = [0, 640, 384, 1152];
        write_screen(&mut emu, 0x4100, 6, 0x9, SCREEN, other, 0);

        let screens = emu.read_screens().unwrap();
        assert_eq!(
            screens,
            [
                // The card of slot $B is the second display of the machine
                GuestScreen {
                    display: 1,
                    left: 0,
                    top: 0,
                    right: 640,
                    bottom: 480,
                    main: true,
                    active: true,
                },
                GuestScreen {
                    display: 0,
                    left: 640,
                    top: 0,
                    right: 1152,
                    bottom: 384,
                    main: false,
                    active: false,
                },
            ]
        );

        // The absolute mouse: a position on a display is where the guest puts that display,
        // and a display that the guest doesn't use takes none
        let mtemp = |emu: &mut Emulator| {
            let x = emu.config.cpu_inspect_read_word(0x082A, false).unwrap();
            let y = emu.config.cpu_inspect_read_word(0x0828, false).unwrap();
            (x, y)
        };
        emu.screens.clone_from(&screens);
        // The machine takes positions once the guest has set RawMouse, to (15, 15)
        emu.config.cpu_inspect_write_word(0x082C, 15, false);
        emu.config.cpu_inspect_write_word(0x082E, 15, false);
        emu.mouse_update_abs(1, 10, 20);
        assert_eq!(mtemp(&mut emu), (10, 20));
        emu.mouse_update_abs(0, 30, 40);
        assert_eq!(mtemp(&mut emu), (10, 20));
        emu.screens[1].active = true;
        emu.mouse_update_abs(0, 30, 40);
        assert_eq!(mtemp(&mut emu), (670, 40));
    }

    #[test]
    fn a_device_config_that_cannot_be_used_does_not_stop_the_machine() {
        let dir = TestDir::new("refused");
        let no_image = scsi(
            "0",
            Some(DeviceModel::ScsiHardDisk),
            FunctionConfig::HardDisk(HardDiskConfig {
                media: Some(dir.0.join("no such image")),
                ..Default::default()
            }),
        );
        let no_folder = cdrom("3", Some(&dir.0.join("no such folder")));
        let no_slot = cdrom("9", None);
        let devices = vec![
            no_image.clone(),
            cdrom("4", None),
            no_folder.clone(),
            no_slot.clone(),
        ];
        let rom = vec![0; 1024 * 1024];
        let machine = MachineConfig::new(&rom, MacModel::Plus);
        let (mut emu, _, refused) = Emulator::new(&machine, devices).unwrap();

        // What the list couldn't have comes first, then what couldn't be made
        let configs: Vec<_> = refused.iter().map(|r| &r.config).collect();
        assert_eq!(configs, [&no_slot, &no_image, &no_folder]);
        assert_eq!(refused[0].reason, "The bus has no such slot");
        assert!(refused.iter().all(|r| !r.reason.is_empty()));

        // The disk isn't there. The CD-ROM drive whose folder is missing is, empty.
        assert!(emu.device_function(bus_id::SCSI, "0").is_err());
        assert!(matches!(status(&mut emu, "4"), FunctionStatus::Cdrom(_)));
        let FunctionStatus::Cdrom(drive) = status(&mut emu, "3") else {
            panic!("A CD-ROM drive has the Cdrom function");
        };
        assert_eq!(drive.image, None);
    }

    #[test]
    fn a_video_card_is_made_from_its_rom_file() {
        let dir = TestDir::new("video_card");
        let rom = dir.file("card.rom", 4096);
        let card = video_card;
        let mut emu = machine(MacModel::MacII);

        // A second card, with the monitor chosen for it: the machine reports both as given
        let second = card(
            "A",
            DeviceModel::DisplayCard824,
            Some(&rom),
            Some(MacMonitor::RGB12),
        );
        emu.add_device_to(&second, true).unwrap();
        let third = card("B", DeviceModel::MacIIVideoCard, Some(&rom), None);
        emu.add_device_to(&third, true).unwrap();
        assert_eq!(emu.devices()[1..], [second.clone(), third]);
        assert_eq!(
            emu.device_function(bus_id::NUBUS, "A").unwrap().status(),
            FunctionStatus::Display(DisplayStatus { connected: true })
        );

        // A card with nothing on its connector shows no display
        let none = card(
            "C",
            DeviceModel::DisplayCard824,
            Some(&rom),
            Some(MacMonitor::NoMonitor),
        );
        emu.add_device_to(&none, true).unwrap();
        assert_eq!(
            emu.device_function(bus_id::NUBUS, "C").unwrap().status(),
            FunctionStatus::Display(DisplayStatus { connected: false })
        );

        // A card needs its ROM file, is only added when the machine is made, and goes in a
        // slot the machine has
        let no_rom = card("D", DeviceModel::DisplayCard824, None, None);
        assert!(emu.add_device_to(&no_rom, true).is_err());
        let missing = card(
            "D",
            DeviceModel::DisplayCard824,
            Some(&dir.0.join("no")),
            None,
        );
        assert!(emu.add_device_to(&missing, true).is_err());
        let late = card("D", DeviceModel::DisplayCard824, Some(&rom), None);
        assert!(emu.add_device(&late).is_err());
        let mut iicx = machine(MacModel::MacIIcx);
        assert!(iicx.add_device_to(&late, true).is_err());
        // No NuBus card goes in a machine without NuBus
        assert!(
            machine(MacModel::Plus)
                .add_device_to(&second, true)
                .is_err()
        );
    }

    #[test]
    fn the_apple_iie_card_is_made_from_a_device_config() {
        use crate::mac::maclc::pds_iie::{IieCardSettings, IieDiskDevice};

        let settings = IieCardSettings {
            security_jumper: false,
            disk_chain: [IieDiskDevice::UniDisk35, IieDiskDevice::Apple525],
        };
        let card = DeviceConfig {
            bus: bus_id::PDS_LC.into(),
            slot: "0".into(),
            model: Some(DeviceModel::AppleIIePdsCard),
            rom: None,
            function: FunctionConfig::AppleIIeCard(settings),
        };
        for model in [
            MacModel::LC,
            MacModel::LCII,
            MacModel::LCIII,
            MacModel::LC475,
        ] {
            // The card is only added when the machine is made
            let mut emu = machine(model);
            assert!(emu.add_device(&card).is_err());
            emu.add_device_to(&card, true).unwrap();

            // The machine reports it with its settings, and can't lose it
            assert_eq!(emu.devices(), vec![card.clone()]);
            assert!(emu.remove_device(bus_id::PDS_LC, "0").is_err());
            // It came with the drives its settings name, on the bus it adds: the last one
            let buses = emu.buses();
            let disk = buses.last().unwrap();
            assert_eq!(disk.id, bus_id::IIE_DISK);
            let drives = disk.slots.iter().map(|slot| {
                let device = slot.device.as_ref().unwrap();
                (slot.id.as_str(), device.model, device.name.as_deref())
            });
            assert!(drives.eq([
                ("1", DeviceModel::UniDisk35, Some("Apple IIe UniDisk 3.5")),
                (
                    "2",
                    DeviceModel::Apple525Drive,
                    Some("Apple IIe 5.25\" drive 2")
                ),
            ]));
        }

        // It fits no other slot
        let mut se30 = machine(MacModel::SE30);
        let wrong = DeviceConfig {
            bus: bus_id::PDS_SE30.into(),
            ..card
        };
        assert!(se30.add_device_to(&wrong, true).is_err());
    }

    #[test]
    fn the_drives_of_the_apple_iie_card_are_on_its_disk_port() {
        use crate::mac::maclc::pds_iie::{IieCardSettings, IieDiskDevice};

        let settings = IieCardSettings {
            security_jumper: false,
            disk_chain: [IieDiskDevice::UniDisk35, IieDiskDevice::Apple525],
        };
        let card = DeviceConfig {
            bus: bus_id::PDS_LC.into(),
            slot: "0".into(),
            model: Some(DeviceModel::AppleIIePdsCard),
            rom: None,
            function: FunctionConfig::AppleIIeCard(settings),
        };
        for model in [MacModel::LC, MacModel::LCIII, MacModel::LC475] {
            let mut emu = make(model, vec![card.clone()]).unwrap();

            // A drive of the card is reached as the Mac's are
            let floppy = emu.floppy_in(bus_id::IIE_DISK, "2").unwrap();
            assert!(floppy.status().ejected);

            // The machine answers for its own buses only: the emulator reaches the card's
            // through the card
            assert!(emu.config.bus_ops(bus_id::IIE_DISK).is_none());
            assert!(emu.bus_ops(bus_id::IIE_DISK).is_some());

            // Without the card, the machine has no such bus
            assert!(machine(model).bus_ops(bus_id::IIE_DISK).is_none());
        }
    }

    /// The device models of the floppy drives of a machine, in the order of their slots
    fn floppy_drives(emu: &mut Emulator) -> Vec<DeviceModel> {
        let buses = emu.buses();
        let bus = buses.iter().find(|bus| bus.id == bus_id::SWIM).unwrap();
        bus.slots
            .iter()
            .map(|slot| slot.device.as_ref().unwrap().model)
            .collect()
    }

    #[test]
    fn every_mac_model_has_its_floppy_drives() {
        use DeviceModel::{Mac400KDrive, Mac800KDrive, MacSuperDrive};
        use strum::IntoEnumIterator;

        for model in MacModel::iter() {
            // The type and the number of drives of each Mac model, as they were before the
            // drives became devices
            let (drive, count) = match model {
                MacModel::Early128K | MacModel::Early512K => (Mac400KDrive, 2),
                MacModel::Early512Ke | MacModel::Plus | MacModel::MacII => (Mac800KDrive, 2),
                MacModel::SE => (Mac800KDrive, 3),
                MacModel::SeFdhd | MacModel::Portable | MacModel::Portable15MB => {
                    (MacSuperDrive, 3)
                }
                MacModel::Classic
                | MacModel::MacIIFDHD
                | MacModel::MacIIx
                | MacModel::MacIIcx
                | MacModel::SE30
                | MacModel::LC
                | MacModel::LCII
                | MacModel::Quadra700 => (MacSuperDrive, 2),
                MacModel::LCIII | MacModel::LC475 | MacModel::Quadra800 => (MacSuperDrive, 1),
                // No `SWIM` bus: its floppy controller is its own
                MacModel::Lisa1 | MacModel::Lisa25 | MacModel::Lisa210 => continue,
            };
            let mut emu = machine(model);
            assert_eq!(floppy_drives(&mut emu), vec![drive; count], "{model}");
        }
    }

    #[test]
    fn drives_of_another_type_take_the_place_of_those_of_the_mac_model() {
        let drive = |slot: &str| DeviceConfig {
            bus: bus_id::SWIM.into(),
            slot: slot.into(),
            model: Some(DeviceModel::Mac800KPwmDrive),
            rom: None,
            function: FunctionConfig::Floppy,
        };
        let mut emu = make(MacModel::Early128K, vec![drive("1"), drive("2")]).unwrap();
        assert_eq!(
            floppy_drives(&mut emu),
            vec![DeviceModel::Mac800KPwmDrive; 2]
        );

        // They are in the list the machine can be made from again
        let configs = emu.devices();
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[1].bus, bus_id::SWIM);
        assert_eq!(configs[1].slot, "2");
        assert_eq!(configs[1].model, Some(DeviceModel::Mac800KPwmDrive));
    }

    #[test]
    fn a_floppy_is_loaded_and_ejected_by_slot() {
        use snow_floppy::loaders::{FloppyImageSaver, Moof};
        use snow_floppy::{FloppyBitData, FloppyType};

        let dir = TestDir::new("floppy");
        let path = dir.0.join("disk.moof");
        let blank = FloppyBitData::new(FloppyType::Mac800K, "disk");
        Moof::save_file(&blank, &path.to_string_lossy()).unwrap();
        let mut emu = plus();
        assert_eq!(emu.slot_label(bus_id::SWIM, "1"), "Floppy #1");
        assert_eq!(emu.slot_label(bus_id::SCSI, "3"), "SCSI ID #3");

        emu.load_media(bus_id::SWIM, "1", &path, true).unwrap();
        let floppy = emu.floppy_in(bus_id::SWIM, "1").unwrap();
        assert!(!floppy.status().ejected);
        assert_eq!(floppy.status().title, "disk");
        // A Plus has no drive on its third connector
        assert!(emu.load_media(bus_id::SWIM, "3", &path, true).is_err());
        assert!(emu.floppy_in(bus_id::SCSI, "0").is_err());

        // The frontend gets the image of the ejected disk, with the ids of its slot
        emu.status_update().unwrap();
        emu.event_recv.try_iter().count();
        emu.eject_media(bus_id::SWIM, "1").unwrap();
        emu.status_update().unwrap();
        let mut ejected = vec![];
        for event in emu.event_recv.try_iter() {
            if let EmulatorEvent::FloppyEjected(bus, slot, title) = event {
                ejected.push((bus, slot, title));
            }
        }
        assert_eq!(
            ejected,
            [("SWIM".to_string(), "1".to_string(), "disk".to_string())]
        );
        assert!(emu.floppy_in(bus_id::SWIM, "1").unwrap().status().ejected);
    }

    #[test]
    fn a_paused_machine_writes_its_floppies_back() {
        use std::time::Instant;

        use crate::devices::floppy_manager::{FloppyDiskMut, WRITEBACK_DELAY};
        use crate::tickable::Tickable;
        use snow_floppy::loaders::{FloppyImageSaver, Moof};
        use snow_floppy::{FloppyBitData, FloppyType};

        let dir = TestDir::new("paused");
        let path = dir.0.join("disk.moof");
        let blank = FloppyBitData::new(FloppyType::Mac800K, "disk");
        Moof::save_file(&blank, &path.to_string_lossy()).unwrap();
        let mut emu = plus();
        emu.load_floppy(bus_id::SWIM, "1", &path, FloppyAccessMode::Writeback)
            .unwrap();
        assert!(!emu.run);

        // The last write was a second ago, and the drive didn't stop since
        let floppy = emu.floppy_in(bus_id::SWIM, "1").unwrap();
        let Some(FloppyDiskMut::Bits(disk)) = floppy.disk_mut() else {
            panic!("no disk of bits in the drive");
        };
        disk.dirty = true;
        disk.written = false;
        disk.last_write = Instant::now().checked_sub(WRITEBACK_DELAY);

        emu.devices_update().unwrap();
        emu.event_recv.try_iter().count();

        // The disk is saved, and the frontend is told
        emu.tick(1, ()).unwrap();
        let mut dirty = vec![];
        for event in emu.event_recv.try_iter() {
            if let EmulatorEvent::DeviceStatus(_, _, Some(FunctionStatus::Floppy(status))) = event {
                dirty.push(status.dirty);
            }
        }
        assert_eq!(dirty, [false]);
    }

    #[test]
    fn a_floppy_drive_is_only_added_when_the_machine_is_made() {
        let mut emu = machine(MacModel::LCIII);
        let drive = |slot: &str| DeviceConfig {
            bus: bus_id::SWIM.into(),
            slot: slot.into(),
            model: Some(DeviceModel::MacSuperDrive),
            rom: None,
            function: FunctionConfig::Floppy,
        };
        // The LC III has one drive, and a second connector
        let e = emu.add_device(&drive("2")).unwrap_err();
        assert_eq!(
            e.to_string(),
            "SuperDrive can't be added once the machine is made"
        );
        assert!(emu.remove_device(bus_id::SWIM, "1").is_err());
        assert_eq!(floppy_drives(&mut emu), [DeviceModel::MacSuperDrive]);
        // The drive that is there takes a device config that changes nothing, and stays
        assert!(emu.add_device(&drive("1")).is_err());
        emu.configure_device(&drive("1")).unwrap();
    }

    #[test]
    fn a_status_is_sent_when_it_changes() {
        let dir = TestDir::new("status");
        let image = dir.file("disc.iso", 4096);
        let mut emu = plus();
        // A new machine sends its list, and no status of the SCSI bus: its slots are empty
        assert_eq!(device_events(&emu), (1, vec![]));

        // A new device: the list again, then its status
        emu.add_device(&cdrom("3", None)).unwrap();
        emu.status_update().unwrap();
        let empty = CdromStatus {
            image: None,
            folder: None,
        };
        let sent = |cdrom| {
            (
                1,
                vec![("3".to_string(), Some(FunctionStatus::Cdrom(cdrom)))],
            )
        };
        assert_eq!(device_events(&emu), sent(empty));

        // Nothing changed: nothing is sent
        emu.status_update().unwrap();
        assert_eq!(device_events(&emu), (0, vec![]));

        // A disc: its status, once, and no list
        emu.load_media(bus_id::SCSI, "3", &image, false).unwrap();
        emu.status_update().unwrap();
        emu.status_update().unwrap();
        let (lists, statuses) = sent(CdromStatus {
            image: Some(image),
            folder: None,
        });
        assert_eq!(device_events(&emu), (lists - 1, statuses.clone()));

        // Another device: the new list, and every status again
        emu.add_device(&cdrom("4", None)).unwrap();
        emu.status_update().unwrap();
        let (lists, again) = device_events(&emu);
        assert_eq!(lists, 1);
        assert_eq!(again.len(), 2);
        assert_eq!(again[0], statuses[0]);

        // A device removed: the new list, and the status of what is left
        emu.remove_device(bus_id::SCSI, "3").unwrap();
        emu.status_update().unwrap();
        let (lists, left) = device_events(&emu);
        assert_eq!((lists, left.len()), (1, 1));
        assert_eq!(left[0].0, "4");
    }

    #[test]
    fn the_machine_is_reported_as_the_list_it_is_made_from() {
        let dir = TestDir::new("report");
        let image = dir.file("disk.img", 1024 * 1024);
        dir.file("disc.iso", 4096);
        // An image can only be in one drive
        let other = TestDir::new("report_other");
        other.file("other.iso", 4096);
        let mut emu = plus();
        let disk = scsi(
            "0",
            Some(DeviceModel::ScsiHardDisk),
            FunctionConfig::HardDisk(HardDiskConfig {
                media: Some(image),
                ..Default::default()
            }),
        );
        let configs = vec![disk, cdrom("3", Some(&dir.0)), cdrom("5", None)];
        for config in &configs {
            emu.add_device(config).unwrap();
        }
        assert_eq!(emu.devices(), configs);

        // The list shows each device in its slot, with its Config as it is now
        let buses = emu.buses();
        let bus = buses.iter().find(|bus| bus.id == bus_id::SCSI).unwrap();
        let slot = |id: &str| bus.slots.iter().find(|s| s.id == id).unwrap();
        assert_eq!(slot("1").device, None);
        let drive = slot("3").device.as_ref().unwrap();
        assert_eq!(drive.model, DeviceModel::ScsiCdrom);
        assert_eq!(drive.function, configs[1].function);
        assert_eq!(drive.name, None);

        // A change of a Config is a change of the list
        device_events(&emu);
        emu.cdrom_set_folder(bus_id::SCSI, "5", &other.0).unwrap();
        emu.status_update().unwrap();
        assert_eq!(device_events(&emu).0, 1);
        assert_eq!(emu.devices()[2], cdrom("5", Some(&other.0)));

        // A second machine made from the report reports the same
        let report = emu.devices();
        drop(emu);
        let mut second = plus();
        for config in &report {
            second.add_device(config).unwrap();
        }
        assert_eq!(second.devices(), report);
    }

    #[test]
    fn a_hard_disk_and_a_cdrom_drive_are_added_and_removed() {
        let dir = TestDir::new("add");
        let image = dir.file("disk.img", 1024 * 1024);
        let mut emu = plus();

        let disk = scsi(
            "0",
            Some(DeviceModel::ScsiHardDisk),
            FunctionConfig::HardDisk(HardDiskConfig {
                media: Some(image.clone()),
                ..Default::default()
            }),
        );
        emu.add_device(&disk).unwrap();
        let FunctionStatus::HardDisk(disk) = status(&mut emu, "0") else {
            panic!("A hard disk has the HardDisk function");
        };
        assert_eq!(disk.media, Some(image));
        assert_eq!(disk.capacity, 1024 * 1024);

        emu.add_device(&cdrom("3", None)).unwrap();
        assert!(matches!(status(&mut emu, "3"), FunctionStatus::Cdrom(_)));

        emu.remove_device(bus_id::SCSI, "0").unwrap();
        assert!(emu.device_function(bus_id::SCSI, "0").is_err());
        // An empty slot has nothing to remove
        assert!(emu.remove_device(bus_id::SCSI, "0").is_err());
    }

    /// A copy of a workspace carries its adapter's address: when another Snow on the computer
    /// uses it, the adapter gets another, and it can get a new one at any time
    #[cfg(feature = "ethernet")]
    #[test]
    fn an_ethernet_address_another_snow_uses_is_replaced() {
        let mut emu = plus();
        let mac = [0x00, 0x80, 0x19, 0xfe, 0x00, std::process::id() as u8];
        // The other Snow's lock
        let lock_file = if cfg!(unix) {
            std::path::PathBuf::from(format!(
                "/tmp/snow-ethernet-{}.lock",
                format_mac(mac).replace(':', "")
            ))
        } else {
            std::env::temp_dir().join(format!(
                "snow-ethernet-{}.lock",
                format_mac(mac).replace(':', "")
            ))
        };
        let other = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_file)
            .unwrap();
        other.lock().unwrap();

        emu.add_device(&scsi(
            "4",
            Some(DeviceModel::DaynaPortScsiLink),
            FunctionConfig::Ethernet(EthernetConfig {
                mac: Some(mac),
                link: EthernetLinkType::Down,
            }),
        ))
        .unwrap();
        let FunctionStatus::Ethernet(ethernet) = status(&mut emu, "4") else {
            panic!("An Ethernet adapter has the Ethernet function");
        };
        assert_ne!(ethernet.mac, mac);
        assert_eq!(ethernet.mac[..3], mac[..3]);

        let renewed = emu.renew_ethernet_address(bus_id::SCSI, "4").unwrap();
        assert_ne!(renewed, ethernet.mac);
        let FunctionStatus::Ethernet(ethernet) = status(&mut emu, "4") else {
            panic!("An Ethernet adapter has the Ethernet function");
        };
        assert_eq!(ethernet.mac, renewed);

        // An address of one's own: not one another Snow uses, with a warning for a prefix
        // that isn't the maker's
        assert!(emu.set_ethernet_address(bus_id::SCSI, "4", mac).is_err());
        let chosen = [0x00, 0x80, 0x19, 0xfd, 0x00, std::process::id() as u8];
        assert_eq!(
            emu.set_ethernet_address(bus_id::SCSI, "4", chosen).unwrap(),
            None
        );
        let FunctionStatus::Ethernet(ethernet) = status(&mut emu, "4") else {
            panic!("An Ethernet adapter has the Ethernet function");
        };
        assert_eq!(ethernet.mac, chosen);
        let apple = [0x08, 0x00, 0x07, 0xfd, 0x00, std::process::id() as u8];
        assert!(
            emu.set_ethernet_address(bus_id::SCSI, "4", apple)
                .unwrap()
                .is_some()
        );
        for own in [renewed, chosen, apple] {
            let _ = std::fs::remove_file(lock_file.with_file_name(format!(
                "snow-ethernet-{}.lock",
                format_mac(own).replace(':', "")
            )));
        }

        drop(other);
        let _ = std::fs::remove_file(lock_file);
    }

    #[cfg(feature = "ethernet")]
    #[test]
    fn an_ethernet_adapter_gets_its_address_and_its_link() {
        let mut emu = plus();
        let mac = [0x00, 0x80, 0x19, 1, 2, 3];
        let adapter = |link| {
            scsi(
                "4",
                Some(DeviceModel::DaynaPortScsiLink),
                FunctionConfig::Ethernet(EthernetConfig {
                    mac: Some(mac),
                    link,
                }),
            )
        };
        emu.add_device(&adapter(EthernetLinkType::Down)).unwrap();
        let FunctionStatus::Ethernet(ethernet) = status(&mut emu, "4") else {
            panic!("An Ethernet adapter has the Ethernet function");
        };
        assert_eq!((ethernet.mac, ethernet.link), (mac, EthernetLinkType::Down));
        // The adapter has a name for the menus, and its Config has its address and its link
        assert_eq!(
            device_in(&mut emu, bus_id::SCSI, "4"),
            Some(Device {
                model: DeviceModel::DaynaPortScsiLink,
                rom: None,
                function: adapter(EthernetLinkType::Down).function,
                name: Some("DaynaPORT SCSI/Link".to_string()),
            })
        );

        // No interface of the host has this index: the adapter stays, with its link down
        assert!(
            emu.configure_device(&adapter(EthernetLinkType::Bridge(u32::MAX)))
                .is_err()
        );
        let FunctionStatus::Ethernet(ethernet) = status(&mut emu, "4") else {
            panic!("An Ethernet adapter has the Ethernet function");
        };
        assert_eq!(ethernet.link, EthernetLinkType::Down);

        // One made with no address gets a random one, with the maker's prefix, which its
        // Config then has
        emu.add_device(&scsi(
            "6",
            Some(DeviceModel::DaynaPortScsiLink),
            FunctionConfig::Ethernet(EthernetConfig {
                mac: None,
                link: EthernetLinkType::Down,
            }),
        ))
        .unwrap();
        let FunctionStatus::Ethernet(random) = status(&mut emu, "6") else {
            panic!("An Ethernet adapter has the Ethernet function");
        };
        assert_eq!(random.mac[..3], [0x00, 0x80, 0x19]);
        let device = device_in(&mut emu, bus_id::SCSI, "6").unwrap();
        let FunctionConfig::Ethernet(config) = device.function else {
            panic!("An Ethernet adapter has an Ethernet Config");
        };
        assert_eq!(config.mac, Some(random.mac));
    }

    #[cfg(feature = "ethernet")]
    #[test]
    fn the_quadra_700_and_800_have_built_in_ethernet() {
        use crate::devices::built_in;

        fn ethernet(emu: &mut Emulator) -> crate::devices::EthernetStatus {
            let function = emu.device_function(bus_id::BUILT_IN, built_in::ETHERNET);
            match function.unwrap().status() {
                FunctionStatus::Ethernet(ethernet) => ethernet,
                _ => panic!("The built-in Ethernet has the Ethernet function"),
            }
        }

        for model in [MacModel::Quadra700, MacModel::Quadra800] {
            // With no device config, it has a random address with Apple's prefix and its link down
            let mut emu = make(model, vec![]).unwrap();
            let status = ethernet(&mut emu);
            assert_eq!(status.mac[..3], [0x08, 0x00, 0x07]);
            assert_eq!(status.link, EthernetLinkType::Down);
            // It has a name for the menus
            let device = device_in(&mut emu, bus_id::BUILT_IN, built_in::ETHERNET).unwrap();
            assert_eq!(device.name.as_deref(), Some("Built-in Ethernet"));

            // It has the address of its device config, which is reported with its device model
            let mac = new_ethernet_address([0x08, 0x00, 0x07], &[]);
            let config = |link| DeviceConfig {
                bus: bus_id::BUILT_IN.into(),
                slot: built_in::ETHERNET.into(),
                model: None,
                rom: None,
                function: FunctionConfig::Ethernet(EthernetConfig {
                    mac: Some(mac),
                    link,
                }),
            };
            let mut emu = make(model, vec![config(EthernetLinkType::Down)]).unwrap();
            assert_eq!(ethernet(&mut emu).mac, mac);
            let reported = DeviceConfig {
                model: Some(DeviceModel::BuiltInSonic),
                ..config(EthernetLinkType::Down)
            };
            assert_eq!(emu.devices(), [reported]);

            // No interface of the host has this index. The machine is made all the same, with
            // the link of its Ethernet down, and the failure is reported.
            let rom = vec![0; 1024 * 1024];
            let machine = MachineConfig::new(&rom, model);
            let devices = vec![config(EthernetLinkType::Bridge(u32::MAX))];
            let (mut emu, _, refused) = Emulator::new(&machine, devices).unwrap();
            assert_eq!(refused.len(), 1);
            assert_eq!(refused[0].config.slot, built_in::ETHERNET);
            assert_eq!(
                (ethernet(&mut emu).mac, ethernet(&mut emu).link),
                (mac, EthernetLinkType::Down)
            );
        }
    }

    #[cfg(feature = "ethernet")]
    #[test]
    fn an_ethernet_card_goes_in_a_nubus_slot() {
        let dir = TestDir::new("nubus_ethernet");
        let rom = dir.file("video.rom", 0);
        let mac = new_ethernet_address([0x08, 0x00, 0x07], &[]);
        let card = DeviceConfig {
            bus: bus_id::NUBUS.into(),
            slot: "C".into(),
            model: Some(DeviceModel::AppleEthernetNbTp),
            rom: None,
            function: FunctionConfig::Ethernet(EthernetConfig {
                mac: Some(mac),
                link: EthernetLinkType::Down,
            }),
        };
        let mut devices = video_configs(MacModel::MacIIx, &rom);
        devices.push(card.clone());
        let mut emu = make(MacModel::MacIIx, devices.clone()).unwrap();
        assert_eq!(emu.devices(), devices);
        let device = device_in(&mut emu, bus_id::NUBUS, "C").unwrap();
        assert_eq!(
            device.name.as_deref(),
            Some("Apple Ethernet NB Twisted-Pair Card")
        );
        let function = emu.device_function(bus_id::NUBUS, "C").unwrap();
        let FunctionStatus::Ethernet(ethernet) = function.status() else {
            panic!("An Ethernet card has the Ethernet function");
        };
        assert_eq!(ethernet.mac, mac);

        // With no address in its config, it gets one with Apple's prefix
        let mut devices = video_configs(MacModel::MacIIx, &rom);
        let mut no_address = card.clone();
        no_address.function = FunctionConfig::Ethernet(EthernetConfig {
            mac: None,
            link: EthernetLinkType::Down,
        });
        devices.push(no_address);
        let mut emu = make(MacModel::MacIIx, devices).unwrap();
        let function = emu.device_function(bus_id::NUBUS, "C").unwrap();
        let FunctionStatus::Ethernet(ethernet) = function.status() else {
            panic!("An Ethernet card has the Ethernet function");
        };
        assert_eq!(ethernet.mac[..3], [0x08, 0x00, 0x07]);

        // It shows no screen: a Macintosh II needs a video card too
        assert!(make(MacModel::MacIIx, vec![card]).is_err());
    }

    #[cfg(feature = "ethernet")]
    #[test]
    fn a_daynaport_goes_in_the_pds_of_an_se30() {
        let dir = TestDir::new("se30_ethernet");
        let rom = dir.file("video.rom", 0);
        let mac = new_ethernet_address([0x00, 0x80, 0x19], &[]);
        let card = DeviceConfig {
            bus: bus_id::PDS_SE30.into(),
            slot: "0".into(),
            model: Some(DeviceModel::DaynaPortEsi30),
            rom: None,
            function: FunctionConfig::Ethernet(EthernetConfig {
                mac: Some(mac),
                link: EthernetLinkType::Down,
            }),
        };
        let mut devices = video_configs(MacModel::SE30, &rom);
        devices.push(card.clone());
        let mut emu = make(MacModel::SE30, devices.clone()).unwrap();
        assert_eq!(emu.devices(), devices);
        let device = device_in(&mut emu, bus_id::PDS_SE30, "0").unwrap();
        assert_eq!(device.name.as_deref(), Some("DaynaPORT E/si30"));
        let function = emu.device_function(bus_id::PDS_SE30, "0").unwrap();
        let FunctionStatus::Ethernet(ethernet) = function.status() else {
            panic!("An Ethernet card has the Ethernet function");
        };
        assert_eq!(ethernet.mac, mac);

        // It fits no LC
        let lc = DeviceConfig {
            bus: bus_id::PDS_LC.into(),
            ..card
        };
        assert!(machine(MacModel::LC).add_device_to(&lc, true).is_err());
    }

    #[cfg(feature = "ethernet")]
    #[test]
    fn an_ethernet_card_goes_in_the_pds_slot_of_an_lc() {
        let mac = new_ethernet_address([0x08, 0x00, 0x07], &[]);
        let card = |model, rom: Option<&Path>| DeviceConfig {
            bus: bus_id::PDS_LC.into(),
            slot: "0".into(),
            model: Some(model),
            rom: rom.map(Path::to_path_buf),
            function: FunctionConfig::Ethernet(EthernetConfig {
                mac: Some(mac),
                link: EthernetLinkType::Down,
            }),
        };
        let twisted_pair = card(DeviceModel::AppleEthernetLcTp, None);
        for model in [
            MacModel::LC,
            MacModel::LCII,
            MacModel::LCIII,
            MacModel::LC475,
        ] {
            let mut emu = make(model, vec![twisted_pair.clone()]).unwrap();
            assert_eq!(emu.devices(), vec![twisted_pair.clone()]);
            let device = device_in(&mut emu, bus_id::PDS_LC, "0").unwrap();
            assert_eq!(
                device.name.as_deref(),
                Some("Apple Ethernet LC Twisted-Pair Card")
            );
            let function = emu.device_function(bus_id::PDS_LC, "0").unwrap();
            let FunctionStatus::Ethernet(ethernet) = function.status() else {
                panic!("An Ethernet card has the Ethernet function");
            };
            assert_eq!(ethernet.mac, mac);
        }

        // The Ethernet LC Card needs the image of its declaration ROM
        let dir = TestDir::new("lc_ethernet");
        let not_a_rom = dir.file("card.rom", 0x8000);
        for rom in [None, Some(not_a_rom.as_path())] {
            let machine = MachineConfig::new(&[0; 1024 * 1024], MacModel::LC);
            let devices = vec![card(DeviceModel::AppleEthernetLc, rom)];
            let (_, _, refused) = Emulator::new(&machine, devices).unwrap();
            assert_eq!(refused.len(), 1);
        }
    }

    #[cfg(feature = "printer")]
    #[test]
    fn a_printer_is_added() {
        let mut emu = plus();
        emu.attach_printer(6, PathBuf::from("pages")).unwrap();
        let FunctionStatus::Printer(printer) = status(&mut emu, "6") else {
            panic!("A printer has the Printer function");
        };
        assert_eq!(printer.output_dir, PathBuf::from("pages"));
    }

    #[cfg(feature = "printer")]
    #[test]
    fn a_printer_given_no_folder_uses_the_default_folder() {
        fn folder(emu: &mut Emulator, slot: &str) -> PathBuf {
            let FunctionStatus::Printer(printer) = status(emu, slot) else {
                panic!("A printer has the Printer function");
            };
            printer.output_dir
        }
        let printer = |slot| {
            scsi(
                slot,
                Some(DeviceModel::LaserWriterIISC),
                FunctionConfig::Printer(PrinterConfig::default()),
            )
        };

        // A printer that is there when the folder is given, and one added after
        let mut emu = plus();
        emu.add_device(&printer("5")).unwrap();
        emu.attach_printer(4, PathBuf::from("pages")).unwrap();
        assert_eq!(folder(&mut emu, "5"), std::env::current_dir().unwrap());
        emu.set_default_print_dir(PathBuf::from("desktop"));
        emu.add_device(&printer("6")).unwrap();
        assert_eq!(folder(&mut emu, "5"), PathBuf::from("desktop"));
        assert_eq!(folder(&mut emu, "6"), PathBuf::from("desktop"));
        // A printer that was given a folder keeps it
        assert_eq!(folder(&mut emu, "4"), PathBuf::from("pages"));
        // The list the machine can be made from again has what the frontend gave
        assert!(emu.devices().contains(&printer("5")));
    }

    #[test]
    fn a_cdrom_drive_gets_the_sound_output() {
        use crate::renderer::{AudioProvider, AudioSink, null_audio_sink};
        use std::sync::Mutex;

        /// Counts the streams it is asked for
        struct Provider(usize);

        impl AudioProvider for Provider {
            fn create_stream(&mut self, _: i32, _: u8, _: u16) -> Result<Box<dyn AudioSink>> {
                self.0 += 1;
                Ok(null_audio_sink())
            }
        }

        // The machine's own sound asks for its streams
        let provider = Arc::new(Mutex::new(Provider(0)));
        plus().set_audio_provider(provider.clone()).unwrap();
        let machine = provider.lock().unwrap().0;

        // A drive that is there when the sound output is set, and one added after
        let provider = Arc::new(Mutex::new(Provider(0)));
        let mut emu = plus();
        emu.add_device(&cdrom("3", None)).unwrap();
        emu.set_audio_provider(provider.clone()).unwrap();
        assert_eq!(provider.lock().unwrap().0, machine + 1);
        emu.add_device(&cdrom("4", None)).unwrap();
        assert_eq!(provider.lock().unwrap().0, machine + 2);
    }

    #[test]
    fn a_message_names_a_scsi_slot_by_its_id() {
        let emu = plus();
        assert_eq!(emu.slot_label(bus_id::SCSI, "3"), "SCSI ID #3");
    }

    #[test]
    fn a_taken_slot_keeps_its_device() {
        let dir = TestDir::new("taken");
        dir.file("disc.iso", 4096);
        let mut emu = plus();
        emu.add_device(&cdrom("3", None)).unwrap();

        // No device is added to a slot that has one
        let disk = scsi(
            "3",
            Some(DeviceModel::ScsiHardDisk),
            FunctionConfig::HardDisk(HardDiskConfig::default()),
        );
        assert!(emu.add_device(&disk).is_err());
        assert!(emu.add_device(&cdrom("3", Some(&dir.0))).is_err());
        assert!(emu.configure_device(&disk).is_err());
        assert!(matches!(status(&mut emu, "3"), FunctionStatus::Cdrom(_)));

        // The Config of the same device model, or of none, gives the drive its folder
        emu.configure_device(&cdrom("3", Some(&dir.0))).unwrap();
        let with_folder = FunctionStatus::Cdrom(CdromStatus {
            image: Some(dir.0.join("disc.iso")),
            folder: Some(dir.0.clone()),
        });
        assert_eq!(status(&mut emu, "3"), with_folder);
        let no_model = scsi("3", None, FunctionConfig::Cdrom(CdromConfig::default()));
        emu.configure_device(&no_model).unwrap();
        assert_eq!(status(&mut emu, "3"), with_folder);
        // An empty slot has nothing to configure
        assert!(emu.configure_device(&cdrom("4", None)).is_err());
    }

    #[test]
    fn a_folder_that_cannot_be_read_does_not_cost_the_drive() {
        let dir = TestDir::new("missing");
        let missing = dir.0.join("missing");
        let mut emu = plus();
        assert!(emu.add_device(&cdrom("3", Some(&missing))).is_err());
        assert_eq!(
            status(&mut emu, "3"),
            FunctionStatus::Cdrom(CdromStatus {
                image: None,
                folder: Some(missing),
            })
        );
    }

    #[test]
    fn what_the_machine_does_not_have_is_refused() {
        let mut emu = plus();
        let mut config = cdrom("3", None);
        config.bus = "NuBus".into();
        assert!(emu.add_device(&config).is_err());
        assert!(emu.add_device(&cdrom("7", None)).is_err());
        assert!(emu.add_device(&cdrom("03", None)).is_err());
        // An empty slot needs a device model
        let no_model = scsi("3", None, FunctionConfig::Cdrom(CdromConfig::default()));
        assert!(emu.add_device(&no_model).is_err());
        // A hard disk whose image can't be read isn't made
        let disk = scsi(
            "0",
            Some(DeviceModel::ScsiHardDisk),
            FunctionConfig::HardDisk(HardDiskConfig {
                media: Some("no such file".into()),
                ..Default::default()
            }),
        );
        assert!(emu.add_device(&disk).is_err());
        assert!(emu.device_function(bus_id::SCSI, "0").is_err());

        // The first Macs have no SCSI bus
        let mut emu = machine(MacModel::Early512K);
        assert!(emu.add_device(&cdrom("3", None)).is_err());
    }

    #[test]
    fn a_disk_image_that_is_not_a_file_is_the_storage_of_a_disk() {
        struct Image(Vec<u8>);

        impl DiskImage for Image {
            fn byte_len(&self) -> usize {
                self.0.len()
            }

            fn read_bytes(&self, offset: usize, length: usize) -> Vec<u8> {
                self.0[offset..offset + length].to_vec()
            }

            fn write_bytes(&mut self, offset: usize, data: &[u8]) {
                self.0[offset..offset + data.len()].copy_from_slice(data);
            }

            fn media_bytes(&self) -> Option<&[u8]> {
                Some(&self.0)
            }

            fn image_path(&self) -> Option<&Path> {
                None
            }
        }

        let mut emu = plus();
        emu.attach_disk_image_at(Box::new(Image(vec![0; 4096])), 0)
            .unwrap();
        let FunctionStatus::HardDisk(disk) = status(&mut emu, "0") else {
            panic!("A hard disk has the HardDisk function");
        };
        assert_eq!((disk.media, disk.capacity), (None, 4096));
        // The disk has its storage: another image is refused
        assert!(
            emu.attach_disk_image_at(Box::new(Image(vec![])), 0)
                .is_err()
        );
    }

    /// The device config of an HD20 in a slot of the chain of the floppy port
    fn hd20(slot: &str, media: &Path) -> DeviceConfig {
        DeviceConfig {
            bus: bus_id::HD20.into(),
            slot: slot.into(),
            model: Some(DeviceModel::Hd20),
            rom: None,
            function: FunctionConfig::HardDisk(HardDiskConfig {
                media: Some(media.to_path_buf()),
                ..Default::default()
            }),
        }
    }

    /// The status of the hard disk in a slot of the chain
    fn hd20_status(emu: &mut Emulator, slot: &str) -> (Option<PathBuf>, usize) {
        let function = emu.device_function(bus_id::HD20, slot).unwrap();
        let FunctionStatus::HardDisk(disk) = function.status() else {
            panic!("An HD20 has the HardDisk function");
        };
        (disk.media, disk.capacity)
    }

    #[test]
    fn the_hd20_chain_is_on_the_macs_that_drive_an_hd20() {
        use bus_id::{BUILT_IN, HD20, SCSI, SWIM};
        use strum::IntoEnumIterator;

        let without = [
            MacModel::LC,
            MacModel::LCII,
            MacModel::LCIII,
            MacModel::LC475,
            MacModel::Quadra700,
            MacModel::Quadra800,
        ];
        for model in MacModel::iter() {
            let has_chain = model.buses().iter().any(|bus| bus.id == HD20);
            assert_eq!(
                has_chain,
                !without.contains(&model) && !model.is_lisa(),
                "{model}"
            );
        }

        // The chain comes after SCSI
        let ids = |model: MacModel| -> Vec<String> {
            model.buses().into_iter().map(|bus| bus.id).collect()
        };
        assert_eq!(ids(MacModel::Early512Ke), [SWIM, HD20, BUILT_IN]);
        assert_eq!(ids(MacModel::Plus), [SWIM, SCSI, HD20, BUILT_IN]);

        // An HD20 on a Mac with no chain is refused
        let dir = TestDir::new("hd20_none");
        let rom = vec![0; 1024 * 1024];
        let devices = vec![hd20("1", &dir.file("a.img", 1024 * 1024))];
        let machine = MachineConfig::new(&rom, MacModel::LCIII);
        let (_, _, refused) = Emulator::new(&machine, devices.clone()).unwrap();
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].config, devices[0]);
        assert_eq!(refused[0].reason, "This Mac model has no such bus");
    }

    #[test]
    fn hd20s_are_fixed_and_their_images_are_changed() {
        let dir = TestDir::new("hd20_chain");
        let a = dir.file("a.img", 1024 * 1024);
        let b = dir.file("b.img", 2 * 1024 * 1024);
        let c = dir.file("c.img", 1024 * 1024);

        // A machine is made with its HD20s in the slots that the list names: a place of the
        // chain can stay empty, and a drive can have no disk
        let mut no_image = hd20("2", &a);
        no_image.function = FunctionConfig::HardDisk(HardDiskConfig::default());
        let devices = vec![hd20("1", &a), no_image, hd20("4", &b)];
        let mut emu = make(MacModel::Early512Ke, devices.clone()).unwrap();
        assert_eq!(emu.devices(), devices);
        assert_eq!(
            hd20_status(&mut emu, "4"),
            (Some(b.clone()), 2 * 1024 * 1024)
        );
        assert_eq!(hd20_status(&mut emu, "2"), (None, 0));
        assert_eq!(emu.slot_label(bus_id::HD20, "4"), "HD20 #4");

        // No HD20 comes or goes while the machine runs
        assert!(emu.add_device(&hd20("3", &c)).is_err());
        assert!(emu.remove_device(bus_id::HD20, "1").is_err());

        // Its image is loaded or changed instead
        let FunctionMut::HardDisk(disk) = emu.device_function(bus_id::HD20, "2").unwrap() else {
            panic!("An HD20 has the HardDisk function");
        };
        disk.load(&c).unwrap();
        assert_eq!(hd20_status(&mut emu, "2"), (Some(c.clone()), 1024 * 1024));
        let FunctionMut::HardDisk(disk) = emu.device_function(bus_id::HD20, "4").unwrap() else {
            panic!("An HD20 has the HardDisk function");
        };
        assert!(disk.load(&dir.0.join("gone.img")).is_err());
        assert_eq!(hd20_status(&mut emu, "4"), (Some(b), 2 * 1024 * 1024));

        // Or taken out, which leaves the drive with none
        emu.eject_media(bus_id::HD20, "4").unwrap();
        assert_eq!(hd20_status(&mut emu, "4"), (None, 0));
        assert!(emu.eject_media(bus_id::HD20, "4").is_err());

        // An HD20 doesn't go on the SCSI bus, nor a SCSI disk on the chain
        let rom = vec![0; 1024 * 1024];
        let mut on_scsi = hd20("1", &a);
        on_scsi.bus = bus_id::SCSI.into();
        let mut scsi_disk = hd20("1", &a);
        scsi_disk.model = Some(DeviceModel::ScsiHardDisk);
        let machine = MachineConfig::new(&rom, MacModel::Plus);
        let (_, _, refused) = Emulator::new(&machine, vec![on_scsi, scsi_disk]).unwrap();
        assert_eq!(refused.len(), 2);
    }

    /// 5 MB, in blocks of 532 bytes
    const LISA_DISK_SIZE: usize = 9728 * 532;

    /// The device config of a hard disk on the parallel port of a Lisa
    fn lisa_disk(model: DeviceModel, media: PathBuf) -> DeviceConfig {
        DeviceConfig {
            bus: bus_id::LISA_PARALLEL.into(),
            slot: "0".into(),
            model: Some(model),
            rom: None,
            function: FunctionConfig::HardDisk(HardDiskConfig {
                media: Some(media),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn a_lisa_hard_disk_is_added_and_removed() {
        let dir = TestDir::new("lisa_disk");
        let mut emu = machine(MacModel::Lisa25);
        let video = emu.devices();
        let image = dir.file("p.image", LISA_DISK_SIZE);
        let disk = lisa_disk(DeviceModel::ProFile, image.clone());
        emu.add_device(&disk).unwrap();
        let status = emu
            .device_function(bus_id::LISA_PARALLEL, "0")
            .unwrap()
            .status();
        let FunctionStatus::HardDisk(status) = status else {
            panic!("Not a hard disk");
        };
        assert_eq!(status.media, Some(image));
        assert_eq!(status.capacity, LISA_DISK_SIZE);
        assert_eq!(emu.devices(), [vec![disk.clone()], video.clone()].concat());

        // The port has one place
        assert!(emu.add_device(&disk).is_err());
        let other = lisa_disk(DeviceModel::ProFile, dir.file("q.image", LISA_DISK_SIZE));
        emu.remove_device(bus_id::LISA_PARALLEL, "0").unwrap();
        assert_eq!(emu.devices(), video);
        emu.add_device(&other).unwrap();
        assert_eq!(emu.devices(), [vec![other], video.clone()].concat());

        // A disk is made with its size setting, which the list of devices keeps
        let mut whole = disk.clone();
        let FunctionConfig::HardDisk(config) = &mut whole.function else {
            panic!("Not a hard disk");
        };
        config.full_size = true;
        emu.remove_device(bus_id::LISA_PARALLEL, "0").unwrap();
        emu.add_device(&whole).unwrap();
        assert_eq!(emu.devices(), [vec![whole], video].concat());

        // A ProFile needs its image, and only a Lisa has the port
        let mut none = disk.clone();
        none.function = FunctionConfig::HardDisk(HardDiskConfig::default());
        emu.remove_device(bus_id::LISA_PARALLEL, "0").unwrap();
        assert!(emu.add_device(&none).is_err());
        assert!(plus().add_device(&disk).is_err());
    }

    #[cfg(feature = "savestates")]
    #[test]
    fn a_save_state_holds_the_images_of_the_hd20s() {
        let dir = TestDir::new("hd20_state");
        let a = dir.file("a.img", 1024 * 1024);
        let b = dir.file("b.img", 2 * 1024 * 1024);
        std::fs::write(&a, vec![0xA5; 1024 * 1024]).unwrap();
        let devices = vec![hd20("1", &a), hd20("2", &b)];
        let mut emu = make(MacModel::Early512Ke, devices).unwrap();
        let state = dir.0.join("machine.snows");
        emu.save_state(&state, None).unwrap();
        drop(emu);

        // Each disk carries on from a temporary copy of its image
        let tmp = dir.0.join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        let (mut restored, _) = Emulator::load_state(&state, &tmp).unwrap();
        assert_eq!(restored.temp_files().len(), 2);
        let (copy_a, size_a) = hd20_status(&mut restored, "1");
        let (copy_b, size_b) = hd20_status(&mut restored, "2");
        assert_eq!(size_a, 1024 * 1024);
        assert_eq!(size_b, 2 * 1024 * 1024);
        let copy_a = copy_a.unwrap();
        assert!(copy_a.starts_with(&tmp) && copy_b.unwrap().starts_with(&tmp));
        assert_eq!(std::fs::read(copy_a).unwrap(), vec![0xA5; 1024 * 1024]);
    }

    /// A save names a disk, not a drive: it saves that disk, wherever it went since
    #[test]
    fn a_save_finds_the_floppy_by_its_number() {
        use crate::devices::floppy_manager::{AnyFloppyDisk, FloppyDisk, FloppyDiskMut};
        use snow_floppy::loaders::{FloppyImageLoader, Moof};
        use snow_floppy::{Floppy, FloppyBitData, FloppyType};

        let dir = TestDir::new("floppy_number");
        let (path, copy_path) = (dir.0.join("a.moof"), dir.0.join("copy.moof"));
        let mut emu = plus();
        let buses = emu.buses();
        let (bus, slot) = floppy_slots(&buses).next().unwrap();
        let (bus, slot) = (bus.id.as_str(), slot.id.as_str());
        let insert = |emu: &mut Emulator, floppy_type| {
            emu.with_floppy(bus, slot, |floppies, _, drive| {
                let disk = FloppyDisk::bits(FloppyBitData::new(floppy_type, ""), None, false);
                floppies.insert(drive, AnyFloppyDisk::Bits(Box::new(disk)))
            })
            .unwrap()
            .unwrap();
            let id = emu.floppy_in(bus, slot).unwrap().status().disk.unwrap();
            emu.update_floppies(false).unwrap();
            id
        };
        let check = |emu: &mut Emulator, id, copy| {
            let path = if copy { &copy_path } else { &path };
            emu.save_floppy(id, path, copy).unwrap();
            let saved = Moof::load(&std::fs::read(path).unwrap(), None).unwrap();
            assert_eq!(saved.get_type(), FloppyType::Mac400K);
            std::fs::remove_file(path).unwrap();
        };

        // In the drive, with a file from then on
        let a = insert(&mut emu, FloppyType::Mac400K);
        check(&mut emu, a, false);

        // Out of it, with another disk in the drive
        let Some(FloppyDiskMut::Bits(disk)) = emu.floppy_in(bus, slot).unwrap().disk_mut() else {
            panic!("The drive has a disk of bits");
        };
        disk.dirty = true;
        let b = insert(&mut emu, FloppyType::Mac800K);
        assert_ne!(a, b);
        assert_eq!(emu.floppies.find_last_ejected(bus, slot), Some(a));
        check(&mut emu, a, true);

        // Kept, once another disk is the last ejected one
        let c = insert(&mut emu, FloppyType::Mac800K);
        assert_eq!(emu.floppies.find_last_ejected(bus, slot), Some(b));
        check(&mut emu, a, true);

        // Disk B, with no writes, is dropped: it isn't mistaken for another
        insert(&mut emu, FloppyType::Mac800K);
        assert_eq!(emu.floppies.find_last_ejected(bus, slot), Some(c));
        assert!(emu.save_floppy(b, &copy_path, true).is_err());
        assert!(!copy_path.exists());
    }

    /// A disk still in a drive goes to the next machine too, if it has writes that aren't saved
    #[test]
    fn a_floppy_with_unsaved_writes_outlives_the_machine() {
        use crate::devices::floppy_manager::FloppyDiskMut;
        use snow_floppy::loaders::{FloppyImageSaver, Moof};
        use snow_floppy::{FloppyBitData, FloppyType};

        let dir = TestDir::new("unsaved_floppy");
        let path = dir.0.join("disk.moof");
        let bits = FloppyBitData::new(FloppyType::Mac800K, "Disk");
        Moof::save_file(&bits, &path.to_string_lossy()).unwrap();

        for dirty in [false, true] {
            let mut emu = make(MacModel::Plus, vec![]).unwrap();
            let buses = emu.buses();
            let (bus, slot) = floppy_slots(&buses).next().unwrap();
            let (bus, slot) = (bus.id.as_str(), slot.id.as_str());
            emu.load_floppy(bus, slot, &path, FloppyAccessMode::NoWriteback)
                .unwrap();
            let Some(FloppyDiskMut::Bits(disk)) = emu.floppy_in(bus, slot).unwrap().disk_mut()
            else {
                panic!("The drive has a disk of bits");
            };
            disk.dirty = dirty;

            let mut next = make(MacModel::Plus, vec![]).unwrap();
            next.set_floppies(emu.take_floppies()).unwrap();
            assert_eq!(next.floppies.find_last_ejected(bus, slot).is_some(), dirty);
            // The frontend knows of the disk before the machine runs
            let events = next.create_event_recv();
            let mut events = events.try_iter();
            let told =
                events.any(|e| matches!(e, EmulatorEvent::KeptFloppies(kept) if kept.len() == 1));
            assert_eq!(told, dirty);
        }
    }

    /// A save state holds the disks out of their drives with writes that aren't saved. They come
    /// back with no file.
    #[cfg(feature = "savestates")]
    #[test]
    fn a_save_state_holds_the_kept_floppies() {
        use crate::devices::floppy_manager::{AnyFloppyDisk, FloppyDiskMut};
        use snow_floppy::FloppyType;

        let dir = TestDir::new("kept_state");
        let mut emu = make(MacModel::Plus, vec![]).unwrap();
        let buses = emu.buses();
        let (bus, slot) = floppy_slots(&buses).next().unwrap();
        let (bus, slot) = (bus.id.as_str(), slot.id.as_str());
        // Many disks: the first of a file and written, then blank ones, of which one isn't written
        let path = dir.0.join("disk.moof");
        for number in 0..20 {
            emu.with_floppy(bus, slot, |floppies, info, drive| {
                floppies.insert_blank(info, drive, FloppyType::Mac800K)
            })
            .unwrap()
            .unwrap();
            if number == 0 {
                emu.with_floppy(bus, slot, |floppies, _, drive| {
                    floppies.save_as(drive, &path, &[])
                })
                .unwrap()
                .unwrap();
            }
            let Some(FloppyDiskMut::Bits(disk)) = emu.floppy_in(bus, slot).unwrap().disk_mut()
            else {
                panic!("The drive has a disk of bits");
            };
            disk.dirty = number != 5;
            emu.eject_media(bus, slot).unwrap();
            if number < 19 {
                emu.update_floppies(false).unwrap();
            }
        }
        // The save takes the disk ejected last out of the drive itself
        let state = dir.0.join("machine.snows");
        emu.save_state(&state, None).unwrap();
        let kept = emu.floppies.kept();
        assert_eq!(kept.len(), 19);
        assert_eq!(kept[0].path.as_ref(), Some(&path));
        let titles = |emu: &Emulator| {
            let kept = emu.floppies.kept().into_iter();
            kept.map(|kept| kept.title).collect::<Vec<_>>()
        };

        // They are all there, with no file
        let (mut restored, _) = Emulator::load_state(&state, &dir.0).unwrap();
        assert_eq!(titles(&restored), titles(&emu));
        let list = restored.floppies.kept();
        assert!(list.iter().all(|kept| kept.path.is_none()));
        let contents = emu.floppies.list_kept_disks().into_iter();
        for (disk, saved) in contents.zip(restored.floppies.list_kept_disks()) {
            let (AnyFloppyDisk::Bits(disk), AnyFloppyDisk::Bits(saved)) = (disk, saved) else {
                panic!("Not disks of bits");
            };
            let bytes = |data| postcard::to_allocvec(data).unwrap();
            assert!(bytes(&disk.data) == bytes(&saved.data));
        }
        // The next blank disk is numbered past theirs
        restored
            .with_floppy(bus, slot, |floppies, info, drive| {
                floppies.insert_blank(info, drive, FloppyType::Mac800K)
            })
            .unwrap()
            .unwrap();
        let drive = restored.floppy_in(bus, slot).unwrap();
        assert_eq!(drive.disk_mut().unwrap().title(), "Blank disk 21");
    }

    #[test]
    fn a_lisa_that_keeps_halting_takes_commands() {
        use crate::emulator::comm::{EmulatorCommand, EmulatorSpeed};
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // Its ROM is zeroes: the CPU halts at once
            let mut emu = machine(MacModel::Lisa25);
            let cmd = emu.create_cmd_sender();
            cmd.send(EmulatorCommand::Run).unwrap();
            cmd.send(EmulatorCommand::SetSpeed(EmulatorSpeed::Uncapped))
                .unwrap();
            for _ in 0..3 {
                crate::tickable::Tickable::tick(&mut emu, 1, ()).unwrap();
            }
            tx.send(()).unwrap();
        });
        let done = rx.recv_timeout(std::time::Duration::from_secs(20));
        assert!(done.is_ok(), "The batch of instructions never ends");
    }

    #[cfg(feature = "savestates")]
    #[test]
    fn a_save_state_holds_the_lisa_hard_disk() {
        let dir = TestDir::new("state_lisa");
        let mut devices = video_configs(MacModel::Lisa25, &dir.file("video.rom", 0));
        // The list is in the order of the buses: the port comes before `Built-in`
        devices.insert(
            0,
            lisa_disk(DeviceModel::ProFile, dir.file("p.image", LISA_DISK_SIZE)),
        );
        let mut emu = make(MacModel::Lisa25, devices.clone()).unwrap();
        assert_eq!(emu.devices(), devices);
        let state = dir.0.join("lisa.snows");
        emu.save_state(&state, None).unwrap();
        drop(emu);
        let (mut restored, displays) = Emulator::load_state(&state, &dir.0).unwrap();
        assert_eq!(displays.len(), 1);
        assert_eq!(restored.devices(), devices);
        let status = restored
            .device_function(bus_id::LISA_PARALLEL, "0")
            .unwrap()
            .status();
        assert!(matches!(status, FunctionStatus::HardDisk(d) if d.capacity == LISA_DISK_SIZE));
    }

    #[test]
    fn a_lisa_floppy_goes_through_the_floppy_function() {
        let dir = TestDir::new("lisa_floppy");
        let mut emu = machine(MacModel::Lisa25);
        let image = dir.file("disk.image", 800 * 512);
        emu.load_media(bus_id::LISA_FDC, "1", &image, true).unwrap();
        let status = emu.device_function(bus_id::LISA_FDC, "1").unwrap().status();
        assert!(matches!(status, FunctionStatus::Floppy(f) if f.title == "disk.image"));
        // A workspace doesn't keep the disk, nor the drive the machine has anyway
        assert_eq!(emu.devices(), []);
        // Nor can the drive be taken out or added again
        assert!(emu.remove_device(bus_id::LISA_FDC, "1").is_err());
        emu.eject_media(bus_id::LISA_FDC, "1").unwrap();
        let status = emu.device_function(bus_id::LISA_FDC, "1").unwrap().status();
        assert!(matches!(status, FunctionStatus::Floppy(f) if f.ejected));
    }

    #[test]
    fn a_lisa_has_three_empty_expansion_slots() {
        let mut emu = machine(MacModel::Lisa25);
        let buses = emu.buses();
        let slots = buses
            .iter()
            .find(|bus| bus.id == bus_id::LISA_SLOT)
            .unwrap();
        let ids: Vec<_> = slots.slots.iter().map(|slot| slot.id.as_str()).collect();
        assert_eq!(ids, ["1", "2", "3"]);
        assert!(slots.slots.iter().all(|slot| slot.device.is_none()));
    }

    #[test]
    fn a_disk_on_a_lisa_parallel_card_is_a_device_of_the_machine() {
        let dir = TestDir::new("lisa_card");
        let card = DeviceConfig {
            bus: bus_id::LISA_SLOT.into(),
            slot: "2".into(),
            model: Some(DeviceModel::LisaParallelCard),
            rom: Some(dir.file("card.rom", 0x800)),
            function: FunctionConfig::GenericAdapter,
        };
        let image = dir.file("p.image", LISA_DISK_SIZE);
        let disk = DeviceConfig {
            bus: "LisaParallel:LisaSlot.2".into(),
            slot: "1".into(),
            ..lisa_disk(DeviceModel::ProFile, image.clone())
        };
        // The card comes before the disk, as in the list a workspace keeps
        let mut emu = make(MacModel::Lisa25, vec![card.clone(), disk.clone()]).unwrap();
        let status = emu
            .device_function("LisaParallel:LisaSlot.2", "1")
            .unwrap()
            .status();
        assert!(matches!(status, FunctionStatus::HardDisk(d) if d.media == Some(image)));
        let devices = emu.devices();
        assert!(devices.contains(&card) && devices.contains(&disk));

        // The other connector takes a disk while the machine runs
        let other = DeviceConfig {
            slot: "0".into(),
            ..disk.clone()
        };
        emu.add_device(&other).unwrap();
        assert!(emu.devices().contains(&other));

        // With no card, the machine has no such bus
        let rom = vec![0; 1024 * 1024];
        let (_, _, refused) =
            Emulator::new(&MachineConfig::new(&rom, MacModel::Lisa25), vec![disk]).unwrap();
        assert_eq!(refused.len(), 1);
    }

    #[test]
    fn the_lisa_video_builds_its_prom() {
        let kit = DeviceConfig {
            bus: bus_id::BUILT_IN.into(),
            slot: built_in::VIDEO.into(),
            model: Some(DeviceModel::LisaVideo),
            rom: None,
            function: FunctionConfig::Display(DisplayConfig {
                monitor: Some(MacMonitor::LisaScreenKit),
                vram_size: None,
            }),
        };
        let mut emu = make(MacModel::Lisa25, vec![kit.clone()]).unwrap();
        assert_eq!(emu.devices(), [kit]);

        // A bad serial number stops the machine
        let rom = vec![0; 1024 * 1024];
        let machine = MachineConfig {
            serial_number: Some("123"),
            ..MachineConfig::new(&rom, MacModel::Lisa25)
        };
        assert!(Emulator::new(&machine, vec![]).is_err());
    }
    #[test]
    fn a_lisa_has_drives_of_its_own() {
        let dir = TestDir::new("lisa");
        let drive = DeviceConfig {
            bus: bus_id::LISA_FDC.into(),
            slot: "1".into(),
            model: Some(DeviceModel::Lisa800KDrive),
            rom: None,
            function: FunctionConfig::Floppy,
        };
        let widget = lisa_disk(DeviceModel::Widget, dir.file("w.image", LISA_DISK_SIZE));
        let mut emu = make(MacModel::Lisa210, vec![drive.clone(), widget.clone()]).unwrap();
        let reported = emu.devices();
        assert!(reported.contains(&drive));
        assert!(reported.contains(&widget));

        // The 2/5 has neither, and its port takes the first entry
        let profile = lisa_disk(DeviceModel::ProFile, dir.file("p.image", LISA_DISK_SIZE));
        let rom = vec![0; 1024 * 1024];
        let machine = MachineConfig::new(&rom, MacModel::Lisa25);
        let (mut emu, _, refused) =
            Emulator::new(&machine, vec![profile.clone(), drive, widget]).unwrap();
        assert_eq!(refused.len(), 2, "{:?}", refused);
        assert_eq!(emu.devices(), [profile]);
    }
    #[test]
    fn the_pfg_is_a_flag_of_the_lisa() {
        let rom = vec![0; 1024 * 1024];
        let machine = MachineConfig {
            pfg_enabled: true,
            ..MachineConfig::new(&rom, MacModel::Lisa25)
        };
        let (mut emu, _, refused) = Emulator::new(&machine, vec![]).unwrap();
        assert!(refused.is_empty(), "{:?}", refused);
        assert!(emu.devices().is_empty());
    }
    #[test]
    fn a_lisa_1_has_two_twiggy_drives() {
        let dir = TestDir::new("lisa_1");
        let mut emu = machine(MacModel::Lisa1);
        let twiggy = dir.file("twiggy.image", 1702 * 512);
        emu.load_media(bus_id::LISA_FDC, "2", &twiggy, true)
            .unwrap();
        let status = emu.device_function(bus_id::LISA_FDC, "2").unwrap().status();
        assert!(matches!(status, FunctionStatus::Floppy(f) if f.title == "twiggy.image"));
        // A Sony disk doesn't fit
        let sony = dir.file("sony.image", 800 * 512);
        assert!(emu.load_media(bus_id::LISA_FDC, "1", &sony, true).is_err());
        let buses = emu.buses();
        let fdc = buses.iter().find(|b| b.id == bus_id::LISA_FDC).unwrap();
        assert_eq!(fdc.slots.len(), 2);
        for slot in &fdc.slots {
            assert_eq!(
                slot.device.as_ref().unwrap().model,
                DeviceModel::LisaTwiggyDrive
            );
        }
    }

    /// The guest ejects the disk of a Twiggy drive. When the machine ends, it can't: a disk with
    /// writes that aren't saved goes to the next machine all the same.
    #[test]
    fn a_twiggy_disk_with_unsaved_writes_outlives_the_machine() {
        let mut emu = machine(MacModel::Lisa1);
        let (bus, slot) = (bus_id::LISA_FDC, "2");
        emu.with_floppy(bus, slot, |floppies, info, drive| {
            floppies.insert_blank(info, drive, snow_floppy::FloppyType::Twiggy)
        })
        .unwrap()
        .unwrap();
        let mut disk = emu.floppy_in(bus, slot).unwrap().disk_mut().unwrap();
        let crate::devices::floppy_manager::FloppyDiskMut::Sectors(disk) = &mut disk else {
            panic!("The drive has a disk of sectors");
        };
        disk.dirty = true;

        let mut next = machine(MacModel::Plus);
        next.set_floppies(emu.take_floppies()).unwrap();
        assert_eq!(next.floppies.kept().len(), 1);
    }
}
