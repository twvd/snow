//! Dialog for connecting an emulated Ethernet adapter to a VDE switch path or vdeplug URL.

use eframe::egui;

/// Modal dialog prompting for a VDE switch socket directory path or `libvdeplug` URL.
#[derive(Default)]
pub struct VdeDialog {
    open: bool,
    bus: String,
    slot: String,
    url: String,
    focus_input: bool,
    result: Option<VdeDialogResult>,
}

pub struct VdeDialogResult {
    pub bus: String,
    pub slot: String,
    pub url: String,
}

impl VdeDialog {
    pub fn open(&mut self, bus: &str, slot: &str, current_url: &str) {
        self.open = true;
        self.bus = bus.to_string();
        self.slot = slot.to_string();
        self.url = current_url.to_string();
        self.focus_input = true;
        self.result = None;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn take_result(&mut self) -> Option<VdeDialogResult> {
        self.result.take()
    }

    pub fn update(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }

        egui::Modal::new(egui::Id::new("VDE switch")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("VDE switch");

            ui.add_space(4.0);
            ui.label("Switch socket path or libvdeplug URL:");
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.url)
                    .desired_width(f32::INFINITY)
                    .hint_text("/tmp/vde.ctl, vde:///path, vxvde://239.0.0.1"),
            );
            if self.focus_input {
                response.request_focus();
                self.focus_input = false;
            }
            let enter_pressed =
                response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

            ui.add_space(4.0);
            ui.weak("Leave empty to connect to the default VDE switch.");
            ui.separator();

            let mut connect = enter_pressed;
            egui::Sides::new().show(
                ui,
                |_ui| {},
                |ui| {
                    if ui.button("Connect").clicked() {
                        connect = true;
                    }
                    if ui.button("Cancel").clicked() {
                        self.open = false;
                    }
                },
            );

            if connect {
                self.result = Some(VdeDialogResult {
                    bus: self.bus.clone(),
                    slot: self.slot.clone(),
                    url: self.url.trim().to_string(),
                });
                self.open = false;
            }
        });
    }
}
