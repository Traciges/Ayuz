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

use crate::components::system::fan_osd;
use crate::services::config::AppConfig;
use crate::services::dbus;
use crate::services::dbus::FanProfile;

/// Cycles Balanced → Performance → Quiet → Balanced. `LowPower` is treated as
/// `Quiet` for cycling purposes (TUF laptops); the daemon falls back internally.
fn next_profile(current: FanProfile) -> FanProfile {
    match current {
        FanProfile::Balanced => FanProfile::Performance,
        FanProfile::Performance => FanProfile::Quiet,
        FanProfile::Quiet | FanProfile::LowPower => FanProfile::Balanced,
    }
}

/// Returns `true` when two fan profiles represent the same UI option
/// (`Quiet` and `LowPower` share the Quiet radio button on TUF laptops).
fn profiles_equivalent(a: FanProfile, b: FanProfile) -> bool {
    matches!(
        (a, b),
        (FanProfile::Balanced, FanProfile::Balanced)
            | (FanProfile::Performance, FanProfile::Performance)
            | (
                FanProfile::Quiet | FanProfile::LowPower,
                FanProfile::Quiet | FanProfile::LowPower
            )
    )
}

/// State for the fan profile settings component.
pub struct FanModel {
    /// Whether the `asusd` daemon is reachable; disables all controls when `false`.
    asusd_available: bool,
    /// The currently active fan profile, used to suppress no-op toggle callbacks.
    current_profile: FanProfile,
    check_performance: gtk::CheckButton,
    check_balanced: gtk::CheckButton,
    check_quiet: gtk::CheckButton,
}

/// Input messages for the fan profile component.
#[derive(Debug)]
pub enum FanMsg {
    /// Switch to the given fan profile and persist the choice.
    ChangeProfile(FanProfile),
    /// Apply a profile without saving (called when switching hardware profiles).
    LoadProfile(FanProfile),
    /// Cycle to the next profile (triggered by the FN+F global hotkey).
    CycleFromHotkey,
}

/// Async command results for the fan profile component.
#[derive(Debug)]
pub enum FanCommandOutput {
    /// Result of the initial `asusd` availability check.
    AsusdChecked(bool),
    /// Initial profile read on startup — sync state without showing the OSD.
    InitialProfile(FanProfile),
    /// Confirmation that the profile was successfully applied.
    ProfileSet(FanProfile),
    /// Setting the profile failed; carries the previous profile for rollback.
    SetError {
        previous: FanProfile,
        persist_rollback: bool,
        error: String,
    },
    /// An error message to forward as a toast notification.
    Error(String),
}

#[relm4::component(pub)]
impl Component for FanModel {
    type Init = ();
    type Input = FanMsg;
    type Output = String;
    type CommandOutput = FanCommandOutput;

    view! {
        adw::PreferencesGroup {
            set_title: &t!("fan_group_title"),
            set_description: Some(&t!("fan_group_desc")),

            #[template]
            add = &crate::components::widgets::DaemonWarningLabel {
                #[watch]
                set_visible: !model.asusd_available,
                set_label: &t!("asusd_missing_warning"),
            },

            add = &adw::ActionRow {
                set_title: &t!("fan_performance_title"),
                set_subtitle: &t!("fan_performance_subtitle"),
                add_prefix = &model.check_performance.clone(),
                set_activatable_widget: Some(&model.check_performance),
                #[watch]
                set_sensitive: model.asusd_available,
            },

            add = &adw::ActionRow {
                set_title: &t!("fan_balanced_title"),
                set_subtitle: &t!("fan_balanced_subtitle"),
                add_prefix = &model.check_balanced.clone(),
                set_activatable_widget: Some(&model.check_balanced),
                #[watch]
                set_sensitive: model.asusd_available,
            },

            add = &adw::ActionRow {
                set_title: &t!("fan_quiet_title"),
                set_subtitle: &t!("fan_quiet_subtitle"),
                add_prefix = &model.check_quiet.clone(),
                set_activatable_widget: Some(&model.check_quiet),
                #[watch]
                set_sensitive: model.asusd_available,
            },
        }
    }

    fn init(
        _init: Self::Init,
        _root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let check_performance = gtk::CheckButton::new();
        let check_balanced = gtk::CheckButton::new();
        let check_quiet = gtk::CheckButton::new();

        check_balanced.set_group(Some(&check_performance));
        check_quiet.set_group(Some(&check_performance));

        let config = AppConfig::load();
        let saved_profile = FanProfile::from(config.active_profile().fan_profile);
        match saved_profile {
            FanProfile::Performance => check_performance.set_active(true),
            FanProfile::Balanced => check_balanced.set_active(true),
            FanProfile::Quiet | FanProfile::LowPower => check_quiet.set_active(true),
        }

        for (btn, profile) in [
            (&check_performance, FanProfile::Performance),
            (&check_balanced, FanProfile::Balanced),
            (&check_quiet, FanProfile::Quiet),
        ] {
            let sender = sender.clone();
            btn.connect_toggled(move |b| {
                if b.is_active() {
                    sender.input(FanMsg::ChangeProfile(profile));
                }
            });
        }

        let model = FanModel {
            asusd_available: false,
            current_profile: saved_profile,
            check_performance,
            check_balanced,
            check_quiet,
        };

        let widgets = view_output!();

        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let available = dbus::check_asusd_available().await;
                    out.emit(FanCommandOutput::AsusdChecked(available));

                    if !available {
                        return;
                    }

                    match dbus::get_fan_profile().await {
                        Ok(current) if profiles_equivalent(current, saved_profile) => {
                            out.emit(FanCommandOutput::InitialProfile(current));
                        }
                        Ok(_) => match dbus::set_fan_profile(saved_profile).await {
                            // Use InitialProfile on startup sync so the OSD does not flash on launch.
                            Ok(p) => out.emit(FanCommandOutput::InitialProfile(p)),
                            Err(e) => out.emit(FanCommandOutput::Error(e)),
                        },
                        Err(e) => out.emit(FanCommandOutput::Error(e)),
                    }
                })
                .drop_on_shutdown()
        });

        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: FanMsg, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            FanMsg::ChangeProfile(profile) => {
                if !self.asusd_available || profiles_equivalent(profile, self.current_profile) {
                    return;
                }
                let previous = self.current_profile;
                self.current_profile = profile;
                AppConfig::update(|c| c.active_profile_mut().fan_profile = profile as u32);

                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            match dbus::set_fan_profile(profile).await {
                                Ok(p) => out.emit(FanCommandOutput::ProfileSet(p)),
                                Err(error) => out.emit(FanCommandOutput::SetError {
                                    previous,
                                    persist_rollback: true,
                                    error,
                                }),
                            }
                        })
                        .drop_on_shutdown()
                });
            }
            FanMsg::CycleFromHotkey => {
                if !self.asusd_available {
                    return;
                }
                let previous = self.current_profile;
                let target = next_profile(self.current_profile);
                self.current_profile = target;
                AppConfig::update(|c| c.active_profile_mut().fan_profile = target as u32);

                self.sync_radio_buttons(target);

                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            match dbus::set_fan_profile(target).await {
                                Ok(p) => out.emit(FanCommandOutput::ProfileSet(p)),
                                Err(error) => out.emit(FanCommandOutput::SetError {
                                    previous,
                                    persist_rollback: true,
                                    error,
                                }),
                            }
                        })
                        .drop_on_shutdown()
                });
            }
            FanMsg::LoadProfile(profile) => {
                if !self.asusd_available || profiles_equivalent(profile, self.current_profile) {
                    return;
                }
                let previous = self.current_profile;
                self.current_profile = profile;
                self.sync_radio_buttons(profile);

                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            match dbus::set_fan_profile(profile).await {
                                Ok(p) => out.emit(FanCommandOutput::ProfileSet(p)),
                                Err(error) => out.emit(FanCommandOutput::SetError {
                                    previous,
                                    persist_rollback: false,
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
        msg: FanCommandOutput,
        sender: ComponentSender<Self>,
        _root: &Self::Root,
    ) {
        match msg {
            FanCommandOutput::AsusdChecked(available) => {
                self.asusd_available = available;
            }
            FanCommandOutput::InitialProfile(profile) => {
                self.current_profile = profile;
                self.sync_radio_buttons(profile);
            }
            FanCommandOutput::ProfileSet(profile) => {
                let name = match profile {
                    FanProfile::Balanced => "Balanced",
                    FanProfile::Performance => "Performance",
                    FanProfile::Quiet => "Quiet",
                    FanProfile::LowPower => "LowPower",
                };
                tracing::info!("{}", t!("fan_profile_set", profile = name));
                self.current_profile = profile;
                fan_osd::show(profile, AppConfig::load().fan_osd_enabled);
            }
            FanCommandOutput::SetError {
                previous,
                persist_rollback,
                error,
            } => {
                self.current_profile = previous;
                self.sync_radio_buttons(previous);
                if persist_rollback {
                    AppConfig::update(|c| c.active_profile_mut().fan_profile = previous as u32);
                }
                let _ = sender.output(error);
            }
            FanCommandOutput::Error(e) => {
                let _ = sender.output(e);
            }
        }
    }
}

impl FanModel {
    fn sync_radio_buttons(&self, profile: FanProfile) {
        self.check_performance
            .set_active(profile == FanProfile::Performance);
        self.check_balanced
            .set_active(profile == FanProfile::Balanced);
        self.check_quiet
            .set_active(profile == FanProfile::Quiet || profile == FanProfile::LowPower);
    }
}
