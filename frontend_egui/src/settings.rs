use crate::gamepad::GamepadConfig;
use crate::joystick::{JoyBindings, default_bindings};
use crate::workspace::NubusDeviceKind;
use anyhow::Result;
use egui_file_dialog::FileDialogStorage;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use snow_core::devices::{DeviceModel, FloppyImages};
use snow_core::mac::MacModel;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use strum::{Display, EnumIter};

/// Generic tri-state preference for an automatic action.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default, Display, EnumIter)]
pub enum PromptChoice {
    /// Ask the user every time.
    #[default]
    Ask,
    /// Always perform the action without asking.
    Always,
    /// Never perform the action and don't ask.
    Never,
}

/// Mapping of a right modifier key to the Mac's Cmd key
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CmdKeyMapping {
    /// No remapping; right Alt = Option, right Ctrl = Control
    Disabled,
    /// Right Alt maps to Cmd
    #[default]
    RightAlt,
    /// Right Ctrl maps to Cmd
    RightCtrl,
}

/// Custom deserializer that skips entries that cannot be parsed (e.g. a model
/// or card unknown to this version) instead of failing entirely
fn deserialize_vec_lenient<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let values: Vec<serde_json::Value> = Vec::deserialize(deserializer)?;
    let mut out = Vec::new();

    for value in values {
        match serde_json::from_value::<T>(value.clone()) {
            Ok(v) => out.push(v),
            Err(e) => {
                log::warn!("Skipping invalid settings entry {}: {}", value, e);
            }
        }
    }

    Ok(out)
}

/// Custom deserializer for the joystick bindings: the defaults if they
/// cannot be parsed (e.g. a key unknown to this version)
fn deserialize_bindings_lenient<'de, D>(deserializer: D) -> Result<JoyBindings, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_else(|e| {
        log::warn!(
            "Invalid Apple IIe joystick bindings, using the defaults: {}",
            e
        );
        default_bindings()
    }))
}

/// The defaults if the saved gamepad mapping cannot be parsed.
fn deserialize_gamepad_lenient<'de, D>(deserializer: D) -> Result<GamepadConfig, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_else(|e| {
        log::warn!("Invalid gamepad settings, using the defaults: {}", e);
        GamepadConfig::default()
    }))
}

const MAX_RECENT_WORKSPACES: usize = 10;
const MAX_RECENT_IMAGES: usize = 10;

fn bool_true() -> bool {
    true
}

/// A device model with a ROM file, as the settings name it
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(untagged)]
pub enum RomDevice {
    Model(DeviceModel),
    /// Older settings name a card by its kind
    Card(NubusDeviceKind),
}

impl RomDevice {
    fn model(self) -> DeviceModel {
        match self {
            Self::Model(model) => model,
            Self::Card(card) => card.device_model(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct AppSettings {
    pub recent_workspaces: Vec<PathBuf>,
    /// The recent Mac floppy images
    pub recent_floppy_images: Vec<PathBuf>,
    /// The recent images of the floppy drives whose images aren't the Mac's, such as the
    /// Apple IIe Card's, by the label of their files
    pub recent_drive_images: BTreeMap<String, Vec<PathBuf>>,
    pub recent_cd_images: Vec<PathBuf>,
    #[serde(deserialize_with = "deserialize_vec_lenient")]
    pub last_roms: Vec<(MacModel, PathBuf)>,
    // Deprecated; now roms_by_card
    #[serde(skip_serializing)]
    pub last_display_roms: Vec<(MacModel, PathBuf)>,
    /// The ROM file last used for each device model that needs one
    #[serde(deserialize_with = "deserialize_vec_lenient")]
    pub roms_by_card: Vec<(RomDevice, PathBuf)>,

    pub fd_hdd: FileDialogStorage,
    pub fd_cdrom: FileDialogStorage,
    pub fd_cdrom_files: FileDialogStorage,
    pub fd_cdrom_folder: FileDialogStorage,
    pub fd_floppy: FileDialogStorage,
    pub fd_record: FileDialogStorage,
    pub fd_workspace: FileDialogStorage,
    pub fd_state: FileDialogStorage,
    pub fd_shared_dir: FileDialogStorage,
    pub fd_afp_dir: FileDialogStorage,

    pub native_file_dialogs: bool,
    pub hide_mode_toasts: bool,
    pub fastforward_limit_enabled: bool,
    pub fastforward_limit: f64,
    pub dynamic_fastforward: bool,
    #[serde(default = "bool_true")]
    pub auto_relative_mouse_fullscreen: bool,
    /// Use the relative mouse while the Apple IIe Card is in front
    #[serde(default = "bool_true")]
    pub auto_relative_mouse_iie: bool,
    /// Multiplier applied to mouse motion in relative mouse mode
    pub relative_mouse_speed: f32,
    /// Capture the mouse in relative mouse mode
    #[serde(default = "bool_true")]
    pub mouse_capture: bool,
    pub writeback_mode: PromptChoice,
    pub convert_to_moof_mode: PromptChoice,
    /// When true, copy the loaded image to a timestamped sibling file
    /// just before writeback is enabled for it.
    pub backup_on_writeback: bool,
    /// How the right modifier key maps to the Mac's Cmd key
    pub cmd_key_mapping: CmdKeyMapping,
    /// If true, resumes execution when the emulator is reset, even when paused
    #[serde(default = "bool_true")]
    pub run_on_reset: bool,
    /// The host keys and controller buttons of the Apple IIe joystick
    #[serde(deserialize_with = "deserialize_bindings_lenient")]
    pub iie_joystick_bindings: JoyBindings,
    /// Host gamepad mapping for the emulated Mac pointer and keyboard
    #[serde(
        default = "GamepadConfig::default",
        deserialize_with = "deserialize_gamepad_lenient"
    )]
    pub gamepad: GamepadConfig,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            recent_workspaces: Vec::new(),
            recent_floppy_images: Vec::new(),
            recent_drive_images: BTreeMap::new(),
            recent_cd_images: Vec::new(),
            last_roms: Vec::new(),
            last_display_roms: Vec::new(),
            roms_by_card: Vec::new(),
            fd_hdd: Default::default(),
            fd_cdrom: Default::default(),
            fd_cdrom_files: Default::default(),
            fd_cdrom_folder: Default::default(),
            fd_floppy: Default::default(),
            fd_record: Default::default(),
            fd_workspace: Default::default(),
            fd_state: Default::default(),
            fd_shared_dir: Default::default(),
            fd_afp_dir: Default::default(),
            native_file_dialogs: false,
            hide_mode_toasts: false,
            fastforward_limit_enabled: false,
            fastforward_limit: 2.0,
            dynamic_fastforward: false,
            auto_relative_mouse_fullscreen: true,
            auto_relative_mouse_iie: true,
            relative_mouse_speed: 1.0,
            mouse_capture: true,
            writeback_mode: PromptChoice::default(),
            convert_to_moof_mode: PromptChoice::default(),
            backup_on_writeback: false,
            cmd_key_mapping: CmdKeyMapping::default(),
            run_on_reset: true,
            iie_joystick_bindings: default_bindings(),
            gamepad: GamepadConfig::default(),
        }
    }
}

impl AppSettings {
    fn config_path() -> Result<PathBuf> {
        if let Some(mut config_dir) = dirs::config_dir() {
            config_dir.push("snowemu"); // Add vendor
            config_dir.push("Snow"); // Add application name
            std::fs::create_dir_all(&config_dir)?;
            Ok(config_dir.join("settings.json"))
        } else {
            anyhow::bail!("Could not determine config directory");
        }
    }

    pub fn load() -> Self {
        if let Ok(path) = Self::config_path()
            && let Ok(file) = std::fs::File::open(path)
            && let Ok(settings) = serde_json::from_reader(std::io::BufReader::new(file))
        {
            log::info!(
                "Loaded settings from {}",
                Self::config_path().unwrap().display()
            );
            return settings;
        }

        log::warn!("Could not parse settings file, using defaults");
        Default::default()
    }

    pub fn save(&self) {
        if let Err(e) = self.try_save() {
            log::warn!("Failed to save settings: {}", e);
        }
    }

    pub fn try_save(&self) -> Result<()> {
        let path = Self::config_path()?;
        let file = std::fs::File::create(path)?;
        serde_json::to_writer_pretty(file, self)?;
        Ok(())
    }

    pub fn add_recent_workspace(&mut self, path: &Path) {
        let path = if let Ok(p) = path.canonicalize() {
            p
        } else {
            path.to_path_buf()
        };

        self.recent_workspaces.retain(|p| {
            if let Ok(rp) = p.canonicalize() {
                rp != path
            } else {
                *p != path
            }
        });
        self.recent_workspaces.insert(0, path);
        self.recent_workspaces.truncate(MAX_RECENT_WORKSPACES);
        self.save();
    }

    pub fn get_recent_workspaces_for_display(&self) -> Vec<(usize, PathBuf, String)> {
        self.recent_workspaces
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let display_name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                (i + 1, path.clone(), display_name)
            })
            .collect()
    }

    /// The recent images of a kind of floppy image
    fn recent_floppy_images_mut(&mut self, images: FloppyImages) -> &mut Vec<PathBuf> {
        match images {
            FloppyImages::Mac => &mut self.recent_floppy_images,
            FloppyImages::Files { label, .. } => self
                .recent_drive_images
                .entry(label.to_string())
                .or_default(),
        }
    }

    /// Puts a floppy image first in the recent images of its kind
    pub fn add_recent_floppy_image(&mut self, images: FloppyImages, path: &Path) {
        let path = if let Ok(p) = path.canonicalize() {
            p
        } else {
            path.to_path_buf()
        };

        let recent = self.recent_floppy_images_mut(images);
        recent.retain(|p| {
            if let Ok(rp) = p.canonicalize() {
                rp != path
            } else {
                *p != path
            }
        });
        recent.insert(0, path);
        recent.truncate(MAX_RECENT_IMAGES);
        self.save();
    }

    pub fn add_recent_cd_image(&mut self, path: &Path) {
        let path = if let Ok(p) = path.canonicalize() {
            p
        } else {
            path.to_path_buf()
        };

        self.recent_cd_images.retain(|p| {
            if let Ok(rp) = p.canonicalize() {
                rp != path
            } else {
                *p != path
            }
        });
        self.recent_cd_images.insert(0, path);
        self.recent_cd_images.truncate(MAX_RECENT_IMAGES);
        self.save();
    }

    pub fn set_last_rom(&mut self, model: MacModel, path: &Path) {
        self.last_roms.retain(|(m, _)| *m != model);
        self.last_roms.push((model, path.to_path_buf()));
        self.save();
    }

    pub fn get_last_roms(&self) -> Vec<(MacModel, PathBuf)> {
        self.last_roms.clone()
    }

    pub fn get_last_card_roms(&self) -> Vec<(DeviceModel, PathBuf)> {
        let mut out: Vec<(DeviceModel, PathBuf)> = Vec::new();

        // Migrate deprecated last_display_roms
        if let Some((_, p)) = self.last_display_roms.last() {
            out.push((DeviceModel::DisplayCard824, p.clone()));
        }

        for (device, p) in &self.roms_by_card {
            let model = device.model();
            out.retain(|(m, _)| *m != model);
            out.push((model, p.clone()));
        }
        out
    }

    pub fn set_last_card_rom(&mut self, model: DeviceModel, path: &Path) {
        if self
            .get_last_card_roms()
            .contains(&(model, path.to_path_buf()))
        {
            return;
        }
        self.roms_by_card
            .retain(|(device, _)| device.model() != model);
        self.roms_by_card
            .push((RomDevice::Model(model), path.to_path_buf()));
        self.save();
    }

    /// The recent images of a kind of floppy image, for a menu
    pub fn get_recent_floppy_images_for_display(
        &self,
        images: FloppyImages,
    ) -> Vec<(usize, PathBuf, String)> {
        let recent = match images {
            FloppyImages::Mac => Some(&self.recent_floppy_images),
            FloppyImages::Files { label, .. } => self.recent_drive_images.get(label),
        };
        recent
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, path)| {
                let display_name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                (i + 1, path.clone(), display_name)
            })
            .collect()
    }

    pub fn get_recent_cd_images_for_display(&self) -> Vec<(usize, PathBuf, String)> {
        self.recent_cd_images
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let display_name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                (i + 1, path.clone(), display_name)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_models_and_cards_are_skipped() {
        let json = r#"{
            "last_roms": [["Plus", "/a.rom"], ["FutureMac", "/b.rom"], ["SE30", "/c.rom"]],
            "roms_by_card": [["Toby", "/d.rom"], ["FutureCard", "/e.rom"],
                             ["DisplayCard824", "/f.rom"], ["Mdc12", "/g.rom"]],
            "hide_mode_toasts": true
        }"#;
        let settings: AppSettings = serde_json::from_str(json).unwrap();
        assert_eq!(
            settings.last_roms,
            vec![
                (MacModel::Plus, PathBuf::from("/a.rom")),
                (MacModel::SE30, PathBuf::from("/c.rom"))
            ]
        );
        // A card is named by its device model, or by its kind in older settings. The last
        // ROM of a device model is the one that is used.
        assert_eq!(
            settings.get_last_card_roms(),
            vec![
                (DeviceModel::MacIIVideoCard, PathBuf::from("/d.rom")),
                (DeviceModel::DisplayCard824, PathBuf::from("/g.rom"))
            ]
        );
        assert!(settings.hide_mode_toasts);
    }
}
