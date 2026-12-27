//! The dialog for the advanced options of a SCSI hard disk

use eframe::egui;
use snow_core::devices::{DEFAULT_SCSI_NAME, SCSI_NAME_LEN, check_scsi_name};

/// A drive that old versions of Apple HD SC Setup accept, whatever the size of the image
const QUANTUM_NAME: &str = "QUANTUM Q280";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum NameChoice {
    #[default]
    Snow,
    Quantum,
    Custom,
}

#[derive(Default)]
pub struct DiskOptionsDialog {
    open: bool,
    bus: String,
    slot: String,
    label: String,
    choice: NameChoice,
    custom: String,
    result: Option<DiskOptionsDialogResult>,
}

pub struct DiskOptionsDialogResult {
    pub bus: String,
    pub slot: String,
    /// None: the default name
    pub scsi_name: Option<String>,
}

impl DiskOptionsDialog {
    /// Opens it for the disk in a slot, which reports `scsi_name`
    pub fn open(&mut self, bus: &str, slot: &str, label: String, scsi_name: &str) {
        self.open = true;
        self.bus = bus.to_string();
        self.slot = slot.to_string();
        self.label = label;
        self.choice = match scsi_name {
            DEFAULT_SCSI_NAME => NameChoice::Snow,
            QUANTUM_NAME => NameChoice::Quantum,
            _ => NameChoice::Custom,
        };
        self.custom = scsi_name.to_string();
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn take_result(&mut self) -> Option<DiskOptionsDialogResult> {
        self.result.take()
    }

    pub fn update(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }

        egui::Modal::new(egui::Id::new("Disk advanced options")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(format!("Advanced options: {}", self.label));

            ui.add_space(4.0);
            ui.strong("Drive name");
            ui.weak("What the disk answers when software asks which drive it is");
            ui.radio_value(
                &mut self.choice,
                NameChoice::Snow,
                format!("Snow ({DEFAULT_SCSI_NAME})"),
            );
            ui.radio_value(
                &mut self.choice,
                NameChoice::Quantum,
                format!("Quantum ({QUANTUM_NAME})"),
            )
            .on_hover_text(
                "For old versions of Apple HD SC Setup, such as 1.4, which only find the drives \
                 they know",
            );
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.choice, NameChoice::Custom, "Custom");
                ui.add_enabled(
                    self.choice == NameChoice::Custom,
                    egui::TextEdit::singleline(&mut self.custom)
                        .font(egui::TextStyle::Monospace)
                        .char_limit(SCSI_NAME_LEN),
                )
                .on_hover_text(
                    "8 characters for the vendor, padded with spaces, then up to 16 for the \
                     product",
                );
            });

            let error = match self.choice {
                NameChoice::Custom => check_scsi_name(&self.custom).err(),
                _ => None,
            };
            if let Some(e) = &error {
                ui.colored_label(egui::Color32::RED, e.to_string());
            }
            ui.separator();

            egui::Sides::new().show(
                ui,
                |_| (),
                |ui| {
                    if ui
                        .add_enabled(error.is_none(), egui::Button::new("OK"))
                        .clicked()
                    {
                        self.result = Some(DiskOptionsDialogResult {
                            bus: self.bus.clone(),
                            slot: self.slot.clone(),
                            scsi_name: match self.choice {
                                NameChoice::Snow => None,
                                NameChoice::Quantum => Some(QUANTUM_NAME.to_string()),
                                NameChoice::Custom => Some(self.custom.clone()),
                            },
                        });
                        self.open = false;
                    }
                    if ui.button("Cancel").clicked() {
                        self.open = false;
                    }
                },
            );
        });
    }
}
