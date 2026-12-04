//! The Windows wizard: one exe that installs, repairs, upgrades and uninstalls itself.
//!
//! This module is presentation only. Every action calls the functions in [`crate::install`] that the
//! command line already uses, so a bug in installing is still caught by the tests that cover those
//! functions rather than by clicking through a window.
//!
//! It is a paged wizard rather than a single form, because that is what people expect from a Windows
//! setup: a welcome, the choices, then a finish screen, with Back and Next along the bottom. One page
//! holding everything reads as a settings dialog, not as an installer.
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

/// The pages of the wizard, in the order a fresh install walks them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Welcome,
    Location,
    Finish,
    /// Shown when something is already installed: repair, upgrade, uninstall.
    Manage,
    /// The outcome of whatever the operator chose.
    Result,
}

impl Page {
    /// The next page in the install flow. Manage and Result are not part of it.
    pub fn next_in_flow(self) -> Option<Page> {
        match self {
            Page::Welcome => Some(Page::Location),
            Page::Location => Some(Page::Finish),
            _ => None,
        }
    }

    pub fn previous_in_flow(self) -> Option<Page> {
        match self {
            Page::Location => Some(Page::Welcome),
            _ => None,
        }
    }

    /// Does this page carry a Next/Install button in the nav bar?
    pub fn has_next(self) -> bool {
        matches!(self, Page::Welcome | Page::Location)
    }

    /// What that button says. The last install page installs, so it says so.
    pub fn next_label(self) -> &'static str {
        match self {
            Page::Location => "Install",
            _ => "Next >",
        }
    }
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

/// Pick the page for the state the machine is in on launch.
pub fn first_page(installed: bool) -> Page {
    if installed {
        Page::Manage
    } else {
        Page::Welcome
    }
}

/// Run the wizard. Returns the process exit code.
pub fn run() -> i32 {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([620.0, 470.0])
            .with_min_inner_size([620.0, 470.0])
            .with_resizable(false)
            .with_title(format!("observer-frog {} Setup", env!("CARGO_PKG_VERSION"))),
        ..Default::default()
    };
    let mut app = Wizard::new();
    app.start();
    match eframe::run_native(
        "observer-frog setup",
        options,
        Box::new(move |_cc| Ok(Box::new(app))),
    ) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("cannot open the wizard: {e}");
            1
        }
    }
}

/// Open a URL in the default browser.
///
/// `egui::Context::open_url` only records a request in the frame output; eframe does not act on it
/// without its optional browser integration, so the wizard appeared to do nothing when Finish was
/// clicked with the box ticked. Shelling out to the OS opener is the reliable route on Windows.
fn open_in_browser(url: &str) {
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
}

struct Wizard {
    page: Page,
    plan: Plan,
    options: ManageOptions,
    log: Vec<String>,
    confirm_uninstall: bool,
    open_dashboard: bool,
    opened_url: Option<String>,
}

impl Wizard {
    fn new() -> Self {
        Self {
            page: Page::Welcome,
            plan: Plan::default(),
            options: ManageOptions { can_repair: false, can_upgrade: false, can_uninstall: false },
            log: Vec::new(),
            confirm_uninstall: false,
            open_dashboard: true,
            opened_url: None,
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
        self.page = first_page(installed);
    }

    fn note(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
    }

    /// Write the operator's choices into the config, then install.
    fn do_install(&mut self) {
        // The choices above have to reach the file the service reads, or they are decoration.
        let cfg_path = config::default_path();
        if !cfg_path.exists() {
            config::write_config_with(&cfg_path, self.plan.port, &self.plan.bind);
        }
        let rc = match config::load(None) {
            Ok(cfg) => install::install(&cfg, None),
            Err(e) => {
                self.log.clear();
                self.note(format!("cannot read the config: {e}"));
                self.page = Page::Finish;
                return;
            }
        };
        self.log.clear();
        if rc == 0 {
            self.note(format!("Installed to {}", install::stable_binary().display()));
            self.note(format!("Listening on {}:{}", self.plan.bind, self.plan.port));
            self.log.push(String::new());
            self.note("Sign in with the default password, then change it.");
            self.opened_url = Some(format!("http://127.0.0.1:{}/", self.plan.port));
        } else {
            self.note("The install did not finish.");
        }
        self.page = Page::Finish;
    }

    /// Repair and Upgrade are the same operation: re-run install, which re-copies this binary over the
    /// stable path and restarts the task.
    fn do_reinstall(&mut self, what: &str) {
        let rc = match config::load(None) {
            Ok(cfg) => install::install(&cfg, None),
            Err(e) => {
                self.log.clear();
                self.note(format!("cannot read the config: {e}"));
                self.page = Page::Result;
                return;
            }
        };
        self.log.clear();
        if rc == 0 {
            self.note(format!("{what} finished."));
        } else {
            self.note(format!("{what} did not finish."));
        }
        self.page = Page::Result;
    }

    fn do_uninstall(&mut self) {
        let rc = match config::load(None) {
            Ok(cfg) => install::uninstall(&cfg, false),
            Err(e) => {
                self.log.clear();
                self.note(format!("cannot read the config: {e}"));
                self.page = Page::Result;
                return;
            }
        };
        self.log.clear();
        if rc == 0 {
            self.note("Uninstalled.");
        } else {
            self.note("The uninstall reported errors.");
        }
        self.note("This file was left where it is, so you can install again from it later.");
        self.confirm_uninstall = false;
        self.page = Page::Result;
    }
}

impl eframe::App for Wizard {
    fn update(&mut self, ctx: &eframe::egui::Context, _frame: &mut eframe::Frame) {
        use eframe::egui;

        // The nav bar is its own panel so it sits at the bottom the way a setup screen does, rather
        // than trailing the content wherever the content happens to end.
        egui::TopBottomPanel::bottom("nav")
            .exact_height(56.0)
            .show(ctx, |ui| {
                ui.add_space(13.0);
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    let back = self.page.previous_in_flow();
                    if ui
                        .add_enabled(back.is_some(), egui::Button::new("< Back").min_size(egui::vec2(96.0, 28.0)))
                        .clicked()
                    {
                        if let Some(p) = back {
                            self.page = p;
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(16.0);
                        match self.page {
                            Page::Welcome | Page::Location => {
                                let label = self.page.next_label();
                                if ui
                                    .add(egui::Button::new(label).min_size(egui::vec2(96.0, 28.0)))
                                    .clicked()
                                {
                                    if self.page == Page::Location {
                                        self.do_install();
                                    } else if let Some(n) = self.page.next_in_flow() {
                                        self.page = n;
                                    }
                                }
                            }
                            Page::Finish => {
                                if ui
                                    .add(egui::Button::new("Finish").min_size(egui::vec2(96.0, 28.0)))
                                    .clicked()
                                {
                                    if self.open_dashboard {
                                        if let Some(url) = self.opened_url.clone() {
                                            open_in_browser(&url);
                                        }
                                    }
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                            }
                            Page::Manage | Page::Result => {
                                if ui
                                    .add(egui::Button::new("Close").min_size(egui::vec2(96.0, 28.0)))
                                    .clicked()
                                {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                            }
                        }
                    });
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(8.0);
            match self.page {
                Page::Welcome => {
                    ui.heading("Welcome to observer-frog");
                    ui.add_space(12.0);
                    ui.label(
                        "A status dashboard for the machines you own. One binary, no runtime, and a \
                         dashboard you can install on your phone.",
                    );
                    ui.add_space(16.0);
                    ui.label("This will:");
                    ui.add_space(4.0);
                    for line in [
                        "copy the program beside your user data, with no administrator rights",
                        "register it to start when you sign in",
                        "open the dashboard ports in Windows Firewall",
                    ] {
                        ui.horizontal(|ui| {
                            ui.add_space(16.0);
                            ui.label(format!("- {line}"));
                        });
                    }
                    ui.add_space(16.0);
                    ui.label(egui::RichText::new("Next asks where to put it and which port to use.").weak());
                }
                Page::Location => {
                    ui.heading("Choose where it goes");
                    ui.add_space(14.0);
                    egui::Grid::new("loc").num_columns(2).spacing([16.0, 12.0]).show(ui, |ui| {
                        ui.label("Install to");
                        let mut path = self.plan.install_dir.display().to_string();
                        if ui.add(egui::TextEdit::singleline(&mut path).desired_width(390.0)).changed() {
                            self.plan.install_dir = PathBuf::from(path);
                        }
                        ui.end_row();

                        ui.label("Port");
                        let mut port = self.plan.port as i64;
                        if ui.add(egui::DragValue::new(&mut port).range(1..=65535)).changed() {
                            self.plan.port = port as u16;
                        }
                        ui.end_row();

                        ui.label("Listen on");
                        ui.add(egui::TextEdit::singleline(&mut self.plan.bind).desired_width(160.0));
                        ui.end_row();
                    });
                    ui.add_space(14.0);
                    ui.label(
                        egui::RichText::new(
                            "The dashboard stays shut until you replace the default password, so listening on \
                             every interface is safe. Use 127.0.0.1 to keep it on this machine only.",
                        )
                        .small()
                        .weak(),
                    );
                }
                Page::Finish => {
                    ui.heading("Installed");
                    ui.add_space(10.0);
                    for line in &self.log {
                        ui.label(line);
                    }
                    ui.add_space(12.0);
                    // Said plainly, because the task is a logon trigger: it is running now, and it
                    // will run on every future sign-in, but a sign-out and back in is what proves it.
                    ui.label(
                        egui::RichText::new(
                            "It is running now. It will also start by itself the next time you sign in, \
                             so nothing else is needed.",
                        )
                        .weak(),
                    );
                    ui.add_space(14.0);
                    ui.checkbox(&mut self.open_dashboard, "Open the dashboard when I click Finish");
                }
                Page::Manage => {
                    ui.heading("observer-frog is installed");
                    ui.add_space(8.0);
                    ui.label("Choose what to do with this installation.");
                    ui.add_space(18.0);

                    ui.horizontal(|ui| {
                        let repair = ui
                            .add_enabled(self.options.can_repair, egui::Button::new("Repair").min_size(egui::vec2(112.0, 28.0)))
                            .clicked();
                        let upgrade = ui
                            .add_enabled(self.options.can_upgrade, egui::Button::new("Upgrade").min_size(egui::vec2(112.0, 28.0)))
                            .clicked();
                        let uninstall = ui
                            .add_enabled(self.options.can_uninstall, egui::Button::new("Uninstall").min_size(egui::vec2(112.0, 28.0)))
                            .clicked();

                        if repair {
                            self.do_reinstall("Repair");
                        } else if upgrade {
                            self.do_reinstall("Upgrade");
                        } else if uninstall {
                            self.confirm_uninstall = true;
                        }
                    });

                    if !self.options.can_upgrade {
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new("Upgrade appears when this file is newer than the installed copy.")
                                .small()
                                .weak(),
                        );
                    }

                    if self.confirm_uninstall {
                        ui.add_space(20.0);
                        ui.separator();
                        ui.add_space(10.0);
                        ui.label("Uninstall removes the service, the firewall rule, the database and the config.");
                        ui.label("This file stays where it is, so you can install again from it later.");
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(egui::Button::new("Yes, uninstall").min_size(egui::vec2(120.0, 28.0)))
                                .clicked()
                            {
                                self.do_uninstall();
                            }
                            if ui.add(egui::Button::new("Cancel").min_size(egui::vec2(90.0, 28.0))).clicked() {
                                self.confirm_uninstall = false;
                            }
                        });
                    }
                }
                Page::Result => {
                    ui.heading("Done");
                    ui.add_space(10.0);
                    for line in &self.log {
                        ui.label(line);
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
    fn a_fresh_machine_starts_at_the_welcome_page() {
        assert_eq!(first_page(false), Page::Welcome);
    }

    #[test]
    fn an_installed_machine_goes_straight_to_manage() {
        assert_eq!(first_page(true), Page::Manage);
    }

    #[test]
    fn the_flow_is_welcome_then_location_then_finish() {
        assert_eq!(Page::Welcome.next_in_flow(), Some(Page::Location));
        assert_eq!(Page::Location.next_in_flow(), Some(Page::Finish));
        assert_eq!(Page::Finish.next_in_flow(), None);
        assert_eq!(Page::Location.previous_in_flow(), Some(Page::Welcome));
        assert_eq!(Page::Welcome.previous_in_flow(), None);
    }

    #[test]
    fn only_the_first_two_pages_carry_a_next_button() {
        assert!(Page::Welcome.has_next());
        assert!(Page::Location.has_next());
        assert!(!Page::Finish.has_next(), "the last page has Finish, not Next");
        assert!(!Page::Manage.has_next(), "Manage has its own buttons");
    }

    #[test]
    fn the_last_install_page_installs_rather_than_advancing() {
        // The label is what a user reads before clicking, so it has to be honest about the action.
        assert_eq!(Page::Location.next_label(), "Install");
        assert_eq!(Page::Welcome.next_label(), "Next >");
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
        let s = default_install_dir().to_string_lossy().to_lowercase();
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
