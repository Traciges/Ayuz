// Ayuz - Unofficial Control Center for Asus Laptops
// Copyright (C) 2026 Guido Philipp
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

use std::cell::Cell;
use std::rc::Rc;

use gtk4 as gtk;
use gtk4::gdk::RGBA;
use gtk4::prelude::*;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::prelude::*;
use rust_i18n::t;

use crate::services::config::AppConfig;
use crate::services::lamparray;

/// Single-zone colour control for a Vivobook HID LampArray keyboard.
pub struct LampArrayModel;

#[derive(Debug)]
pub enum LampArrayMsg {
    ChangeColour(RGBA),
}

#[derive(Debug)]
pub enum LampArrayCmd {
    Error(String),
}

impl Component for LampArrayModel {
    type Init = ();
    type Input = LampArrayMsg;
    type Output = String;
    type CommandOutput = LampArrayCmd;
    type Root = adw::PreferencesGroup;
    type Widgets = ();

    fn init_root() -> Self::Root {
        adw::PreferencesGroup::new()
    }

    fn init(
        _init: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        root.set_title(&t!("aura_lamp_title"));
        root.set_description(Some(&t!("aura_lamp_desc")));

        let profile = AppConfig::load().active_profile().clone();
        let rgba = RGBA::new(
            profile.aura_colour_r as f32 / 255.0,
            profile.aura_colour_g as f32 / 255.0,
            profile.aura_colour_b as f32 / 255.0,
            1.0,
        );

        let syncing = Rc::new(Cell::new(true));
        let colour_button = gtk::ColorDialogButton::new(Some(gtk::ColorDialog::new()));
        colour_button.set_valign(gtk::Align::Center);
        colour_button.set_rgba(&rgba);
        colour_button.connect_rgba_notify({
            let sender = sender.clone();
            let syncing = syncing.clone();
            move |button| {
                if !syncing.get() {
                    sender.input(LampArrayMsg::ChangeColour(button.rgba()));
                }
            }
        });

        let colour_row = adw::ActionRow::new();
        colour_row.set_title(&t!("aura_colour_title"));
        colour_row.add_suffix(&colour_button);
        root.add(&colour_row);

        syncing.set(false);

        let red = profile.aura_colour_r;
        let green = profile.aura_colour_g;
        let blue = profile.aura_colour_b;
        paint(red, green, blue, &sender);

        ComponentParts {
            model: LampArrayModel,
            widgets: (),
        }
    }

    fn update(&mut self, msg: LampArrayMsg, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            LampArrayMsg::ChangeColour(rgba) => {
                let red = channel(rgba.red());
                let green = channel(rgba.green());
                let blue = channel(rgba.blue());
                AppConfig::update(|config| {
                    let profile = config.active_profile_mut();
                    profile.aura_colour_r = red;
                    profile.aura_colour_g = green;
                    profile.aura_colour_b = blue;
                });
                paint(red, green, blue, &sender);
            }
        }
    }

    fn update_cmd(
        &mut self,
        msg: LampArrayCmd,
        sender: ComponentSender<Self>,
        _root: &Self::Root,
    ) {
        let LampArrayCmd::Error(error) = msg;
        let _ = sender.output(error);
    }
}

fn channel(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn paint(red: u8, green: u8, blue: u8, sender: &ComponentSender<LampArrayModel>) {
    sender.command(move |out, shutdown| {
        shutdown
            .register(async move {
                let result =
                    tokio::task::spawn_blocking(move || lamparray::set_colour(red, green, blue))
                        .await;
                let error = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(error),
                    Err(error) => Some(error.to_string()),
                };
                if let Some(error) = error {
                    out.emit(LampArrayCmd::Error(error));
                }
            })
            .drop_on_shutdown()
    });
}
