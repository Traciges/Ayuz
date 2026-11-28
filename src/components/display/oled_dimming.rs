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

use futures_util::StreamExt;
use gtk4 as gtk;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::prelude::*;
use rust_i18n::t;

use crate::components::display::helpers::DISPLAY_NAME;
use crate::services::commands::{is_kde_desktop, run_command_blocking};
use crate::services::config::AppConfig;
use crate::services::kde_brightness::{session_bus_connection, BrightnessControlProxy};

pub struct OledDimmingModel {
    brightness: u32,
    kde_available: bool,
    debounce_task: Option<tokio::task::JoinHandle<()>>,
    slider_debounce: Option<tokio::task::JoinHandle<()>>,
    listener_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for OledDimmingModel {
    fn drop(&mut self) {
        if let Some(handle) = self.debounce_task.take() {
            handle.abort();
        }
        if let Some(handle) = self.slider_debounce.take() {
            handle.abort();
        }
        if let Some(handle) = self.listener_task.take() {
            handle.abort();
        }
    }
}

#[derive(Debug)]
pub enum OledDimmingMsg {
    SetBrightness(u32),
    LoadProfile(u32),
}

#[derive(Debug)]
pub enum OledDimmingCommandOutput {
    Set(u32),
    Error(String),
    BrightnessChanged,
}

#[relm4::component(pub)]
impl Component for OledDimmingModel {
    type Init = ();
    type Input = OledDimmingMsg;
    type Output = String;
    type CommandOutput = OledDimmingCommandOutput;

    view! {
        adw::PreferencesGroup {
            set_title: &t!("oled_dimming_group_title"),
            set_description: Some(&t!("oled_dimming_group_desc")),

            #[template]
            add = &crate::components::widgets::DaemonWarningLabel {
                #[watch]
                set_visible: !model.kde_available,
                set_label: &t!("kde_required_warning"),
            },

            #[template]
            add = &crate::components::widgets::DaemonWarningLabel {
                set_label: &t!("oled_dimming_warning"),
            },

            add = &adw::ActionRow {
                set_title: &t!("oled_dimming_slider_title"),

                #[watch]
                set_sensitive: model.kde_available,

                add_suffix = &gtk::Scale {
                    set_orientation: gtk::Orientation::Horizontal,
                    set_range: (10.0, 100.0),
                    set_increments: (5.0, 10.0),
                    set_round_digits: 0,
                    #[watch]
                    set_value: model.brightness as f64,
                    set_width_request: 200,
                    connect_value_changed[sender] => move |scale| {
                        sender.input(OledDimmingMsg::SetBrightness(scale.value().round() as u32));
                    },
                },

                add_suffix = &gtk::Label {
                    #[watch]
                    set_label: &format!("{}%", model.brightness),
                    set_width_chars: 5,
                    set_xalign: 1.0,
                },
            },
        }
    }

    fn init(
        _init: Self::Init,
        _root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let config = AppConfig::load();
        let brightness = config.active_profile().oled_dc_dimming;

        let kde_available = is_kde_desktop();
        let listener_task = if kde_available {
            let out = sender.command_sender().clone();
            Some(tokio::spawn(start_brightness_listener(out)))
        } else {
            None
        };

        let model = OledDimmingModel {
            brightness,
            kde_available,
            debounce_task: None,
            slider_debounce: None,
            listener_task,
        };
        let widgets = view_output!();

        if kde_available && brightness < 100 {
            sender.command(move |out, shutdown| {
                shutdown
                    .register(async move {
                        match apply_dimming(brightness).await {
                            Ok(()) => out.emit(OledDimmingCommandOutput::Set(brightness)),
                            Err(e) => out.emit(OledDimmingCommandOutput::Error(e)),
                        }
                    })
                    .drop_on_shutdown()
            });
        }

        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: OledDimmingMsg, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            OledDimmingMsg::SetBrightness(value) => {
                if !self.kde_available || value == self.brightness {
                    return;
                }
                self.brightness = value;
                if let Some(handle) = self.slider_debounce.take() {
                    handle.abort();
                }
                let out = sender.command_sender().clone();
                self.slider_debounce = Some(tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    AppConfig::update(|c| c.active_profile_mut().oled_dc_dimming = value);
                    match apply_dimming(value).await {
                        Ok(()) => out.emit(OledDimmingCommandOutput::Set(value)),
                        Err(e) => out.emit(OledDimmingCommandOutput::Error(e)),
                    }
                }));
            }
            OledDimmingMsg::LoadProfile(value) => {
                if !self.kde_available {
                    return;
                }
                if value == self.brightness {
                    return;
                }
                if let Some(handle) = self.slider_debounce.take() {
                    handle.abort();
                }
                self.brightness = value;
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            match apply_dimming(value).await {
                                Ok(()) => out.emit(OledDimmingCommandOutput::Set(value)),
                                Err(e) => out.emit(OledDimmingCommandOutput::Error(e)),
                            }
                        })
                        .drop_on_shutdown()
                });
            }
        }
    }

    fn update_cmd(
        &mut self,
        msg: OledDimmingCommandOutput,
        sender: ComponentSender<Self>,
        _root: &Self::Root,
    ) {
        match msg {
            OledDimmingCommandOutput::Set(value) => {
                tracing::info!("{}", t!("oled_dimming_set", value = value.to_string()));
            }
            OledDimmingCommandOutput::Error(e) => {
                let _ = sender.output(e);
            }
            OledDimmingCommandOutput::BrightnessChanged => {
                let value = self.brightness;
                if value >= 100 {
                    return;
                }
                if let Some(handle) = self.debounce_task.take() {
                    handle.abort();
                }
                let out = sender.command_sender().clone();
                self.debounce_task = Some(tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                    match apply_dimming(value).await {
                        Ok(()) => out.emit(OledDimmingCommandOutput::Set(value)),
                        Err(e) => out.emit(OledDimmingCommandOutput::Error(e)),
                    }
                }));
            }
        }
    }
}

async fn apply_dimming(value: u32) -> Result<(), String> {
    let arg = format!("output.{}.dimming.{}", DISPLAY_NAME, value);
    run_command_blocking("kscreen-doctor", &[&arg]).await
}

async fn start_brightness_listener(out: relm4::Sender<OledDimmingCommandOutput>) {
    let Ok(conn) = session_bus_connection().await else {
        return;
    };
    let proxy = match BrightnessControlProxy::new(&conn).await {
        Ok(p) => p,
        Err(_) => return,
    };
    let mut stream = match proxy.receive_brightness_changed().await {
        Ok(s) => s,
        Err(_) => return,
    };
    while stream.next().await.is_some() {
        out.emit(OledDimmingCommandOutput::BrightnessChanged);
    }
}
