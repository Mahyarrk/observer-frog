//! The Windows wizard: one exe that installs, repairs, upgrades and uninstalls itself.
//!
//! This module is presentation only. Every action calls the functions in [`crate::install`] that the
//! command line already uses, so a bug in installing is still caught by the tests that cover those
//! functions rather than by clicking through a window.
//!
//! The uninstall path never deletes the file it is running from. On Windows that file is the install
//! media: you install from it, and you come back to it later to uninstall or to reinstall.

#![cfg(windows)]

use crate::config;
use crate::install;
use std::path::PathBuf;

/// What the wizard decided to do, so the caller can report it without the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub install_dir: PathBuf,
    pub port: u16,
    pub bind: String,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            install_dir: default_install_dir(),
            port: 8770,
            bind: "0.0.0.0".to_string(),
        }
    }
}

/// Where a per-user install goes: no elevation, and the state sits beside the binary.
pub fn default_install_dir() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(base) => PathBuf::from(base).join("Programs").join("observer-frog"),
        None => config::state_home(),
    }
}

/// Which of the three screens to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Install,
    Manage,
    Result,
}

/// Which Manage buttons apply right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManageOptions {
    pub can_repair: bool,
    pub can_upgrade: bool,
    pub can_uninstall: bool,
}

/// Decide what Manage offers.
///
/// Repair and Uninstall appear whenever something is installed. Upgrade appears only when the binary
/// running now differs from the one on disk at the stable path, because offering an upgrade that
/// installs the same bytes is a button that appears to do nothing.
pub fn manage_options(installed: bool, running_bytes: Option<u64>, stable_bytes: Option<u64>) -> ManageOptions {
    if !installed {
        return ManageOptions { can_repair: false, can_upgrade: false, can_uninstall: false };
    }
    let differs = match (running_bytes, stable_bytes) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };
    ManageOptions { can_repair: true, can_upgrade: differs, can_uninstall: true }
}

/// Pick the screen for the state the machine is in on launch.
pub fn first_screen(installed: bool) -> Screen {
    if installed {
        Screen::Manage
    } else {
        Screen::Install
    }
}

/// Run the wizard. Returns the process exit code.
pub fn run() -> i32 {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([560.0, 460.0])
            .with_resizable(false)
            .with_title(format!("observer-frog {}", env!("CARGO_PKG_VERSION"))),
        ..Default::default()
    };
    let mut app = Wizard::new();
    match eframe::run_native(
        "observer-frog",
        options,
        Box::new(move |_cc| {
            app.start();
            Ok(Box::new(app))
        }),
    ) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("cannot open the wizard: {e}");
            1
        }
    }
}

struct Wizard {
    screen: Screen,
    plan: Plan,
    options: ManageOptions,
    log: Vec<String>,
    confirm_uninstall: bool,
    done: Option<String>,
    asked_browser: bool,
}

impl Wizard {
    fn new() -> Self {
        Self {
            screen: Screen::Install,
            plan: Plan::default(),
            options: ManageOptions { can_repair: false, can_upgrade: false, can_uninstall: false },
            log: Vec::new(),
            confirm_uninstall: false,
            done: None,
            asked_browser: false,
        }
    }

    /// Read the machine's state once, at launch.
    fn start(&mut self) {
        let installed = match config::load(None) {
            Ok(cfg) => install::is_installed(&cfg),
            // No config yet is the normal fresh-install state, not an error to report.
            Err(_) => false,
        };
        self.options = manage_options(
            installed,
            std::env::current_exe().ok().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()),
            install::stable_binary().metadata().ok().map(|m| m.len()),
        );
        self.screen = first_screen(installed);
    }

    fn note(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
    }
}

impl eframe::App for Wizard {
    fn update(&mut self, ctx: &eframe::egui::Context, _frame: &mut eframe::Frame) {
        use eframe::egui;

        // The wizard finishes by opening the dashboard, which has to happen after the last frame.
        if self.asked_browser {
            if let Some(url) = self.done.clone() {
                ctx.open_url(egui::OpenUrl::new_tab(url));
                self.asked_browser = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading(match self.screen {
                Screen::Install => "Install observer-frog",
                Screen::Manage => "observer-frog is installed",
                Screen::Result => "Done",
            });
            ui.add_space(8.0);

            match self.screen {
                Screen::Install => {
                    ui.label("It will run as you, with no administrator rights, and start itself at logon.");
                    ui.add_space(12.0);

                    ui.horizontal(|ui| {
                        ui.label("Install to");
                        let mut path = self.plan.install_dir.display().to_string();
                        if ui.add(egui::TextEdit::singleline(&mut path).desired_width(360.0)).changed() {
                            self.plan.install_dir = PathBuf::from(path);
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Port");
                        let mut port = self.plan.port as i64;
                        if ui.add(egui::DragValue::new(&mut port).range(1..=65535)).changed() {
                            self.plan.port = port as u16;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Listen on");
                        ui.text_edit_singleline(&mut self.plan.bind);
                    });
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(
                            "The dashboard stays shut until you replace the default password, so listening on \
                             every interface is safe. Use 127.0.0.1 to keep it on this machine.",
                        )
                        .small()
                        .weak(),
                    );

                    ui.add_space(16.0);
                    if ui.button("Install").clicked() {
                        // The choices above have to reach the file the service reads, or the wizard is
                        // decoration. Written before install so the unit points at a config that
                        // already has them.
                        let cfg_path = config::default_path();
                        if !cfg_path.exists() {
                            config::write_config_with(&cfg_path, self.plan.port, &self.plan.bind);
                        }
                        let rc = match config::load(None) {
                            Ok(cfg) => install::install(&cfg, None),
                            Err(e) => {
                                self.note(format!("cannot read the config: {e}"));
                                1
                            }
                        };
                        if rc == 0 {
                            self.done = Some(format!("http://127.0.0.1:{}/", self.plan.port));
                            self.note("installed");
                            self.screen = Screen::Result;
                        } else {
                            self.note("install failed; see the terminal output");
                        }
                    }
                }
                Screen::Manage => {
                    ui.label("Choose what to do with this installation.");
                    ui.add_space(12.0);

                    ui.horizontal(|ui| {
                        if ui.add_enabled(self.options.can_repair, egui::Button::new("Repair")).clicked() {
                            let rc = match config::load(None) {
                                Ok(cfg) => install::install(&cfg, None),
                                Err(e) => {
                                    self.note(format!("cannot read the config: {e}"));
                                    1
                                }
                            };
                            self.done = None;
                            self.note(if rc == 0 { "repaired" } else { "repair failed" });
                            self.screen = Screen::Result;
                        }
                        if ui.add_enabled(self.options.can_upgrade, egui::Button::new("Upgrade")).clicked() {
                            // Re-running install is the upgrade: it copies this binary over the stable
                            // path and restarts the task.
                            let rc = match config::load(None) {
                                Ok(cfg) => install::install(&cfg, None),
                                Err(e) => {
                                    self.note(format!("cannot read the config: {e}"));
                                    1
                                }
                            };
                            self.note(if rc == 0 { "upgraded" } else { "upgrade failed" });
                            self.screen = Screen::Result;
                        }
                        if ui.add_enabled(self.options.can_uninstall, egui::Button::new("Uninstall")).clicked() {
                            self.confirm_uninstall = true;
                        }
                    });

                    if self.confirm_uninstall {
                        ui.add_space(16.0);
                        ui.separator();
                        ui.label("Uninstall removes the service, the firewall rule, the database and the config.");
                        ui.label("This file stays where it is, so you can install again from it later.");
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button("Yes, uninstall").clicked() {
                                let rc = match config::load(None) {
                                    Ok(cfg) => install::uninstall(&cfg, false),
                                    Err(e) => {
                                        self.note(format!("cannot read the config: {e}"));
                                        1
                                    }
                                };
                                self.note(if rc == 0 { "uninstalled; this file was left in place" } else { "uninstall had errors" });
                                self.confirm_uninstall = false;
                                self.screen = Screen::Result;
                            }
                            if ui.button("Cancel").clicked() {
                                self.confirm_uninstall = false;
                            }
                        });
                    }
                }
                Screen::Result => {
                    for line in &self.log {
                        ui.label(line);
                    }
                    ui.add_space(16.0);
                    if let Some(url) = self.done.clone() {
                        ui.label("Sign in with the default password and change it before closing the page.");
                        if ui.button("Open the dashboard").clicked() {
                            self.asked_browser = true;
                        }
                        let _ = url;
                    }
                    if ui.button("Close").clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_machine_opens_the_install_screen() {
        assert_eq!(first_screen(false), Screen::Install);
    }

    #[test]
    fn an_installed_machine_opens_manage() {
        assert_eq!(first_screen(true), Screen::Manage);
    }

    #[test]
    fn upgrade_is_offered_only_when_the_binary_differs() {
        let same = manage_options(true, Some(100), Some(100));
        assert!(same.can_repair && same.can_uninstall, "an install can always be repaired or removed");
        assert!(!same.can_upgrade, "identical bytes are not an upgrade");

        let newer = manage_options(true, Some(120), Some(100));
        assert!(newer.can_upgrade, "a different binary is worth offering");

        let nothing = manage_options(false, None, None);
        assert!(!nothing.can_repair && !nothing.can_upgrade && !nothing.can_uninstall);
    }

    #[test]
    fn a_per_user_install_path_needs_no_elevation() {
        let dir = default_install_dir();
        let s = dir.to_string_lossy().to_lowercase();
        assert!(s.contains("appdata") || s.contains("local"), "expected a per-user path, got {s}");
        assert!(!s.contains("program files"), "Program Files would need elevation every time: {s}");
    }

    #[test]
    fn the_default_port_and_bind_match_the_shipped_defaults() {
        let p = Plan::default();
        assert_eq!(p.port, 8770);
        assert_eq!(p.bind, "0.0.0.0", "the wizard must not quietly narrow what the product defaults to");
    }
}
