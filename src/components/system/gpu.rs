// Ayuz - Unofficial Control Center for Asus Laptops
// Copyright (C) 2026 Guido Philipp
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see https://www.gnu.org/licenses/.

use gtk4 as gtk;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::prelude::*;
use rust_i18n::t;

use crate::services::config::AppConfig;
use crate::services::dbus;
use crate::services::dbus::GfxMode;

/// State for the GPU mode settings component.
pub struct GpuModel {
    /// Whether asusd exposes GPU switching attributes; disables controls when `false`.
    gpu_switching_available: bool,
    /// Whether the deprecated `supergfxd` daemon is still running.
    supergfxd_running: bool,
    /// The currently active GPU mode, used to suppress no-op callback invocations.
    current_mode: GfxMode,
    /// Combined, deduplicated list of modes to display: active mode prepended to supported modes.
    display_modes: Vec<GfxMode>,
    /// Stored reference so `update_cmd` can imperatively update the model and selection.
    combo_row: adw::ComboRow,
}

/// Input messages for the GPU mode component.
#[derive(Debug)]
pub enum GpuMsg {
    /// User selected index `idx` in the mode dropdown.
    ChangeMode(u32),
    /// Apply GPU mode from a profile without saving.
    LoadProfile(u32),
}

/// Async command results for the GPU mode component.
#[derive(Debug)]
pub enum GpuCommandOutput {
    /// Result of the initial GPU switching availability check.
    AvailabilityChecked(bool),
    /// Result of the check for a still-running `supergfxd` daemon.
    SupergfxdDetected(bool),
    /// Current mode and the list of modes available for switching, read at startup.
    InitModeAndSupported(GfxMode, Vec<GfxMode>),
    /// Confirmation that the mode switch was accepted; carries the requested mode.
    ModeSet(GfxMode),
    /// Mode switch failed; carries the previous mode to roll back UI state.
    SetError {
        previous: GfxMode,
        persist_rollback: bool,
        error: String,
    },
    /// An error message to forward as a toast notification.
    Error(String),
}

#[relm4::component(pub)]
impl Component for GpuModel {
    type Init = ();
    type Input = GpuMsg;
    type Output = String;
    type CommandOutput = GpuCommandOutput;

    view! {
        adw::PreferencesGroup {
            set_title: &t!("gpu_group_title"),
            set_description: Some(&t!("gpu_group_desc")),

            #[template]
            add = &crate::components::widgets::DaemonWarningLabel {
                #[watch]
                set_visible: !model.gpu_switching_available,
                set_label: &t!("gpu_switching_unavailable_warning"),
            },

            #[template]
            add = &crate::components::widgets::DaemonWarningLabel {
                remove_css_class: "error",
                add_css_class: "warning",
                set_selectable: true,
                #[watch]
                set_visible: model.supergfxd_running,
                set_label: &t!("supergfxd_running_warning"),
            },

            add = &model.combo_row.clone() -> adw::ComboRow {
                set_title: &t!("gpu_mode_title"),
                set_subtitle: &t!("gpu_mode_subtitle"),

                #[watch]
                set_sensitive: model.gpu_switching_available,
            },

            add = &gtk::Label {
                set_label: &t!("gpu_reboot_warning"),
                add_css_class: "dim-label",
                set_wrap: true,
                set_xalign: 0.0,
                set_margin_top: 8,
                set_margin_start: 12,
                set_margin_end: 12,
                set_margin_bottom: 4,
            },
        }
    }

    fn init(
        _init: Self::Init,
        _root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let combo_row = adw::ComboRow::new();

        combo_row.connect_selected_notify({
            let sender = sender.clone();
            move |row| {
                sender.input(GpuMsg::ChangeMode(row.selected()));
            }
        });

        let saved_mode = GfxMode::from(AppConfig::load().active_profile().gpu_mode);

        // Set a placeholder model so the ComboRow always renders,
        // even before the daemon responds or when it is unavailable.
        combo_row.set_model(Some(&gtk::StringList::new(&[&t!(saved_mode.i18n_key())])));

        let model = GpuModel {
            gpu_switching_available: false,
            supergfxd_running: false,
            current_mode: saved_mode,
            display_modes: Vec::new(),
            combo_row,
        };

        let widgets = view_output!();

        // Single command: check availability first, then read mode only if reachable.
        // This prevents spurious error toasts on laptops without a switchable dGPU.
        sender.command(|out, shutdown| {
            shutdown
                .register(async move {
                    out.emit(GpuCommandOutput::SupergfxdDetected(
                        dbus::is_supergfxd_running().await,
                    ));

                    let available = dbus::check_gpu_switching_available().await;
                    out.emit(GpuCommandOutput::AvailabilityChecked(available));

                    if !available {
                        return;
                    }

                    let current = match dbus::get_gpu_mode().await {
                        Ok(m) => m,
                        Err(e) => {
                            out.emit(GpuCommandOutput::Error(e));
                            return;
                        }
                    };
                    let supported = match dbus::get_supported_gpu_modes().await {
                        Ok(v) => v,
                        Err(e) => {
                            out.emit(GpuCommandOutput::Error(e));
                            return;
                        }
                    };
                    out.emit(GpuCommandOutput::InitModeAndSupported(current, supported));
                })
                .drop_on_shutdown()
        });

        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: GpuMsg, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            GpuMsg::LoadProfile(mode_u32) => {
                if !self.gpu_switching_available {
                    return;
                }
                let mode = GfxMode::from(mode_u32);
                if mode == self.current_mode {
                    return;
                }
                let Some(idx) = self.display_modes.iter().position(|&m| m == mode) else {
                    return;
                };
                let previous = self.current_mode;
                self.current_mode = mode;
                self.combo_row.set_selected(idx as u32);
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            match dbus::set_gpu_mode(mode).await {
                                Ok(m) => out.emit(GpuCommandOutput::ModeSet(m)),
                                Err(error) => out.emit(GpuCommandOutput::SetError {
                                    previous,
                                    persist_rollback: false,
                                    error,
                                }),
                            }
                        })
                        .drop_on_shutdown()
                });
            }
            GpuMsg::ChangeMode(idx) => {
                let Some(&mode) = self.display_modes.get(idx as usize) else {
                    return;
                };
                if mode == self.current_mode {
                    return;
                }
                let previous = self.current_mode;
                self.current_mode = mode;
                AppConfig::update(|c| c.active_profile_mut().gpu_mode = mode as u32);

                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            match dbus::set_gpu_mode(mode).await {
                                Ok(m) => out.emit(GpuCommandOutput::ModeSet(m)),
                                Err(error) => out.emit(GpuCommandOutput::SetError {
                                    previous,
                                    persist_rollback: true,
                                    error,
                                }),
                            }
                        })
                        .drop_on_shutdown()
                });
            }
        }
    }

    fn update_cmd(
        &mut self,
        msg: GpuCommandOutput,
        sender: ComponentSender<Self>,
        _root: &Self::Root,
    ) {
        match msg {
            GpuCommandOutput::AvailabilityChecked(available) => {
                self.gpu_switching_available = available;
            }
            GpuCommandOutput::SupergfxdDetected(running) => {
                self.supergfxd_running = running;
            }
            GpuCommandOutput::InitModeAndSupported(current, supported) => {
                // Build display list: active mode first, then any additional supported modes.
                let mut modes = vec![current];
                for m in supported {
                    if !modes.contains(&m) {
                        modes.push(m);
                    }
                }
                self.display_modes = modes;
                self.current_mode = current;

                let translated: Vec<String> = self.display_modes.iter().map(|m| t!(m.i18n_key()).to_string()).collect();
                let str_refs: Vec<&str> = translated.iter().map(|s| s.as_str()).collect();
                self.combo_row.set_model(Some(&gtk::StringList::new(&str_refs)));

                let selected_idx = self
                    .display_modes
                    .iter()
                    .position(|m| *m == current)
                    .unwrap_or(0) as u32;
                self.combo_row.set_selected(selected_idx);
            }
            GpuCommandOutput::ModeSet(mode) => {
                tracing::info!(
                    "{}",
                    t!("gpu_mode_set", mode = t!(mode.i18n_key()).to_string())
                );
            }
            GpuCommandOutput::SetError {
                previous,
                persist_rollback,
                error,
            } => {
                self.current_mode = previous;
                if let Some(idx) = self.display_modes.iter().position(|&m| m == previous) {
                    self.combo_row.set_selected(idx as u32);
                }
                if persist_rollback {
                    AppConfig::update(|c| c.active_profile_mut().gpu_mode = previous as u32);
                }
                let _ = sender.output(error);
            }
            GpuCommandOutput::Error(e) => {
                let _ = sender.output(e);
            }
        }
    }
}
