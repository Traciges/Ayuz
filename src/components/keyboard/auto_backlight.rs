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
use tokio::sync::watch;

use crate::services::config::AppConfig;
use crate::services::dbus::system_bus_connection;

#[zbus::proxy(
    interface = "org.freedesktop.UPower.KbdBacklight",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower/KbdBacklight"
)]
trait UPowerKbdBacklight {
    #[zbus(name = "SetBrightness")]
    fn set_brightness(&self, value: i32) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "net.hadess.SensorProxy",
    default_service = "net.hadess.SensorProxy",
    default_path = "/net/hadess/SensorProxy"
)]
trait SensorProxy {
    fn claim_light(&self) -> zbus::Result<()>;
    fn release_light(&self) -> zbus::Result<()>;
    #[zbus(property)]
    fn light_level(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn has_ambient_light(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait LogindManager {
    fn get_session(&self, session_id: &str) -> zbus::Result<zbus::zvariant::OwnedObjectPath>;
    fn get_session_by_pid(&self, pid: u32) -> zbus::Result<zbus::zvariant::OwnedObjectPath>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1"
)]
trait LogindSession {
    #[zbus(property)]
    fn locked_hint(&self) -> zbus::Result<bool>;
}

/// State for the ambient-light-based keyboard backlight automation component.
pub struct AutoBacklightModel {
    /// Whether the `iio-sensor-proxy` D-Bus service is reachable.
    sensor_available: bool,
    /// When `true`, the keyboard backlight is raised to max when lux drops below `brighten_threshold`.
    auto_brighten: bool,
    /// When `true`, the keyboard backlight is turned off when lux exceeds `dim_threshold`.
    auto_dim: bool,
    /// Ambient light level (lux) below which auto-brighten triggers.
    brighten_threshold: f64,
    /// Ambient light level (lux) above which auto-dim triggers.
    dim_threshold: f64,
    /// Sender to shut down the running sensor loop (send `false` to stop).
    loop_tx: Option<watch::Sender<bool>>,
    /// Debounce timer for SpinButton threshold edits so rapid clicks don't thrash D-Bus & swayidle.
    threshold_debounce: Option<tokio::task::JoinHandle<()>>,
    /// Last reported ambient light level, displayed in the UI while the loop is active.
    current_lux: Option<f64>,
}

impl Drop for AutoBacklightModel {
    fn drop(&mut self) {
        if let Some(tx) = self.loop_tx.take() {
            let _ = tx.send(false);
        }
        if let Some(handle) = self.threshold_debounce.take() {
            handle.abort();
        }
    }
}

#[derive(Debug)]
pub enum AutoBacklightMsg {
    ToggleAutoBrighten(bool),
    ToggleAutoDim(bool),
    BrightenThresholdChanged(f64),
    DimThresholdChanged(f64),
    LoadProfile {
        brighten: bool,
        dim: bool,
        brighten_threshold: f64,
        dim_threshold: f64,
    },
}

#[derive(Debug)]
pub enum AutoBacklightCommandOutput {
    SensorChecked(bool),
    Error(String),
    LuxUpdated(f64),
    ApplyThresholds,
}

/// Messages forwarded to the parent component.
///
/// [`AmbientChanged`](AutoBacklightOutput::AmbientChanged) notifies the parent that the ambient
/// automation settings were changed interactively, so the idle-timeout component can rebuild its
/// `swayidle` resume command with the new flags and thresholds (issue #39).
#[derive(Debug)]
pub enum AutoBacklightOutput {
    Error(String),
    AmbientChanged,
}

#[relm4::component(pub)]
impl Component for AutoBacklightModel {
    type Init = ();
    type Input = AutoBacklightMsg;
    type Output = AutoBacklightOutput;
    type CommandOutput = AutoBacklightCommandOutput;

    view! {
        adw::PreferencesGroup {
            set_title: &t!("backlight_group_title"),
            set_description: Some(&t!("backlight_group_desc")),

            #[template]
            add = &crate::components::widgets::DaemonWarningLabel {
                #[watch]
                set_visible: !model.sensor_available,
                set_label: &t!("backlight_sensor_missing_warning"),
            },

            add = &adw::ActionRow {
                set_title: &t!("backlight_light_level_title"),
                set_subtitle: &t!("backlight_light_level_subtitle"),

                #[watch]
                set_visible: model.sensor_available && (model.auto_brighten || model.auto_dim),

                add_suffix = &gtk::Label {
                    #[watch]
                    set_label: &match model.current_lux {
                        Some(lux) => format!("{lux:.1} lx"),
                        None => t!("backlight_no_lux").to_string(),
                    },
                    add_css_class: "numeric",
                    set_valign: gtk::Align::Center,
                },
            },

            add = &adw::SwitchRow {
                set_title: &t!("backlight_auto_on_title"),
                set_subtitle: &t!("backlight_auto_on_subtitle"),

                #[watch]
                set_sensitive: model.sensor_available,
                #[watch]
                set_active: model.auto_brighten,

                connect_active_notify[sender] => move |switch| {
                    sender.input(AutoBacklightMsg::ToggleAutoBrighten(switch.is_active()));
                },
            },

            add = &adw::ActionRow {
                set_title: &t!("backlight_threshold_on_title"),
                set_subtitle: &t!("backlight_threshold_on_subtitle"),

                #[watch]
                set_sensitive: model.sensor_available && model.auto_brighten,

                add_suffix = &gtk::SpinButton::with_range(0.0, 1000.0, 1.0) {
                    set_valign: gtk::Align::Center,

                    #[watch]
                    set_value: model.brighten_threshold,

                    connect_value_changed[sender] => move |spin| {
                        sender.input(AutoBacklightMsg::BrightenThresholdChanged(spin.value()));
                    },
                },
            },

            add = &adw::SwitchRow {
                set_title: &t!("backlight_auto_off_title"),
                set_subtitle: &t!("backlight_auto_off_subtitle"),

                #[watch]
                set_sensitive: model.sensor_available,
                #[watch]
                set_active: model.auto_dim,

                connect_active_notify[sender] => move |switch| {
                    sender.input(AutoBacklightMsg::ToggleAutoDim(switch.is_active()));
                },
            },

            add = &adw::ActionRow {
                set_title: &t!("backlight_threshold_off_title"),
                set_subtitle: &t!("backlight_threshold_off_subtitle"),

                #[watch]
                set_sensitive: model.sensor_available && model.auto_dim,

                add_suffix = &gtk::SpinButton::with_range(0.0, 1000.0, 1.0) {
                    set_valign: gtk::Align::Center,

                    #[watch]
                    set_value: model.dim_threshold,

                    connect_value_changed[sender] => move |spin| {
                        sender.input(AutoBacklightMsg::DimThresholdChanged(spin.value()));
                    },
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

        let profile = config.active_profile();
        let model = AutoBacklightModel {
            sensor_available: false,
            auto_brighten: profile.kbd_brighten_active,
            auto_dim: profile.kbd_dim_active,
            brighten_threshold: profile.kbd_brighten_threshold,
            dim_threshold: profile.kbd_dim_threshold,
            loop_tx: None,
            threshold_debounce: None,
            current_lux: None,
        };

        let widgets = view_output!();

        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let available = is_sensor_available().await;
                    out.emit(AutoBacklightCommandOutput::SensorChecked(available));
                })
                .drop_on_shutdown()
        });

        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: AutoBacklightMsg, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            AutoBacklightMsg::ToggleAutoBrighten(active) => {
                if active == self.auto_brighten {
                    return;
                }
                self.auto_brighten = active;
                AppConfig::update(|c| c.active_profile_mut().kbd_brighten_active = active);
                if self.sensor_available {
                    self.update_sensor_loop(sender.clone());
                }
                let _ = sender.output(AutoBacklightOutput::AmbientChanged);
            }
            AutoBacklightMsg::ToggleAutoDim(active) => {
                if active == self.auto_dim {
                    return;
                }
                self.auto_dim = active;
                AppConfig::update(|c| c.active_profile_mut().kbd_dim_active = active);
                if self.sensor_available {
                    self.update_sensor_loop(sender.clone());
                }
                let _ = sender.output(AutoBacklightOutput::AmbientChanged);
            }
            AutoBacklightMsg::BrightenThresholdChanged(value) => {
                if (value - self.brighten_threshold).abs() > f64::EPSILON {
                    self.brighten_threshold = value;
                    self.schedule_threshold_apply(&sender);
                }
            }
            AutoBacklightMsg::DimThresholdChanged(value) => {
                if (value - self.dim_threshold).abs() > f64::EPSILON {
                    self.dim_threshold = value;
                    self.schedule_threshold_apply(&sender);
                }
            }
            AutoBacklightMsg::LoadProfile {
                brighten,
                dim,
                brighten_threshold,
                dim_threshold,
            } => {
                if let Some(handle) = self.threshold_debounce.take() {
                    handle.abort();
                }
                self.auto_brighten = brighten;
                self.auto_dim = dim;
                self.brighten_threshold = brighten_threshold;
                self.dim_threshold = dim_threshold;
                if self.sensor_available {
                    self.update_sensor_loop(sender);
                }
            }
        }
    }

    fn update_cmd(
        &mut self,
        msg: AutoBacklightCommandOutput,
        sender: ComponentSender<Self>,
        _root: &Self::Root,
    ) {
        match msg {
            AutoBacklightCommandOutput::SensorChecked(available) => {
                self.sensor_available = available;
                if available && (self.auto_brighten || self.auto_dim) {
                    self.loop_tx = Some(start_sensor_loop(
                        self.auto_brighten,
                        self.brighten_threshold,
                        self.auto_dim,
                        self.dim_threshold,
                        &sender,
                    ));
                }
            }
            AutoBacklightCommandOutput::Error(e) => {
                let _ = sender.output(AutoBacklightOutput::Error(e));
            }
            AutoBacklightCommandOutput::LuxUpdated(lux) => {
                self.current_lux = Some(lux);
            }
            AutoBacklightCommandOutput::ApplyThresholds => {
                self.threshold_debounce = None;
                let brighten_threshold = self.brighten_threshold;
                let dim_threshold = self.dim_threshold;
                AppConfig::update(|c| {
                    let p = c.active_profile_mut();
                    p.kbd_brighten_threshold = brighten_threshold;
                    p.kbd_dim_threshold = dim_threshold;
                });
                if self.sensor_available {
                    self.update_sensor_loop(sender.clone());
                }
                let _ = sender.output(AutoBacklightOutput::AmbientChanged);
            }
        }
    }
}

impl AutoBacklightModel {
    fn schedule_threshold_apply(&mut self, sender: &ComponentSender<Self>) {
        if let Some(handle) = self.threshold_debounce.take() {
            handle.abort();
        }
        let out = sender.command_sender().clone();
        self.threshold_debounce = Some(tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            out.emit(AutoBacklightCommandOutput::ApplyThresholds);
        }));
    }

    fn update_sensor_loop(&mut self, sender: ComponentSender<Self>) {
        let active = self.auto_brighten || self.auto_dim;

        if active {
            if let Some(tx) = &self.loop_tx {
                let _ = tx.send(false);
            }
            self.loop_tx = Some(start_sensor_loop(
                self.auto_brighten,
                self.brighten_threshold,
                self.auto_dim,
                self.dim_threshold,
                &sender,
            ));
        } else {
            if let Some(tx) = self.loop_tx.take() {
                let _ = tx.send(false);
            }
            self.current_lux = None;
        }
    }
}

/// Returns `true` if the `iio-sensor-proxy` D-Bus service is reachable and reports an ambient light sensor.
async fn is_sensor_available() -> bool {
    let conn = match system_bus_connection().await {
        Ok(c) => c,
        Err(_) => return false,
    };
    let proxy = match SensorProxyProxy::new(&conn).await {
        Ok(p) => p,
        Err(_) => return false,
    };
    proxy.has_ambient_light().await.unwrap_or(false)
}

/// Resolves a logind [`LogindSessionProxy`] for the current desktop session, used to detect
/// whether the screen is locked.
///
/// The session is looked up by `XDG_SESSION_ID` first, falling back to the running process'
/// PID. Returns `None` if logind is unavailable or the session cannot be resolved, in which
/// case callers treat the session as unlocked (preserving the pre-lock-aware behaviour).
async fn resolve_session_proxy(conn: &zbus::Connection) -> Option<LogindSessionProxy<'static>> {
    let manager = LogindManagerProxy::new(conn).await.ok()?;

    let path = match std::env::var("XDG_SESSION_ID") {
        Ok(id) if !id.is_empty() => match manager.get_session(&id).await {
            Ok(p) => Some(p),
            Err(_) => manager.get_session_by_pid(std::process::id()).await.ok(),
        },
        _ => manager.get_session_by_pid(std::process::id()).await.ok(),
    }?;

    LogindSessionProxy::builder(conn)
        .path(path)
        .ok()?
        .build()
        .await
        .ok()
}

/// Returns `true` if the given session reports itself as locked via logind's `LockedHint`.
///
/// A missing proxy or a failed property read is treated as "not locked" so ambient automation
/// keeps working on systems where logind lock state is unavailable.
async fn session_locked(session: Option<&LogindSessionProxy<'_>>) -> bool {
    match session {
        Some(proxy) => proxy.locked_hint().await.unwrap_or(false),
        None => false,
    }
}

/// Sets the keyboard backlight brightness level (0–3) via the UPower D-Bus interface.
///
/// Returns `true` on success; failures are treated as non-fatal by callers.
async fn set_kbd_brightness(kbd_proxy: Option<&UPowerKbdBacklightProxy<'_>>, value: i32) -> bool {
    match kbd_proxy {
        Some(proxy) => proxy.set_brightness(value).await.is_ok(),
        None => false,
    }
}

/// Applies auto-brighten/dim rules for a given lux reading and returns the new brightness level.
///
/// Only adjusts brightness if it would actually change, preventing redundant D-Bus calls.
async fn light_sensor_logic(
    kbd_proxy: Option<&UPowerKbdBacklightProxy<'_>>,
    level: f64,
    auto_brighten: bool,
    brighten_threshold: f64,
    auto_dim: bool,
    dim_threshold: f64,
    mut current_brightness: i32,
) -> i32 {
    if auto_brighten && level < brighten_threshold && current_brightness != 3 {
        if set_kbd_brightness(kbd_proxy, 3).await {
            current_brightness = 3;
        }
    } else if auto_dim && level > dim_threshold && current_brightness != 0 {
        if set_kbd_brightness(kbd_proxy, 0).await {
            current_brightness = 0;
        }
    }
    current_brightness
}

/// Spawns a background task that monitors the ambient light sensor and adjusts the keyboard
/// backlight in response to lux changes.
///
/// A 3-lux hysteresis is applied - changes smaller than 3 lux are ignored to avoid
/// flickering from sensor noise. The task shuts down when `false` is sent on the returned
/// [`watch::Sender`].
fn start_sensor_loop(
    auto_brighten: bool,
    brighten_threshold: f64,
    auto_dim: bool,
    dim_threshold: f64,
    sender: &ComponentSender<AutoBacklightModel>,
) -> watch::Sender<bool> {
    let (tx, mut rx) = watch::channel(true);
    let out = sender.command_sender().clone();

    tokio::spawn(async move {
        let conn = match system_bus_connection().await {
            Ok(c) => c,
            Err(e) => {
                out.emit(AutoBacklightCommandOutput::Error(e));
                return;
            }
        };

        let proxy = match SensorProxyProxy::new(&conn).await {
            Ok(p) => p,
            Err(e) => {
                out.emit(AutoBacklightCommandOutput::Error(
                    t!("error_sensor_proxy", error = e.to_string()).to_string(),
                ));
                return;
            }
        };

        let kbd_proxy = UPowerKbdBacklightProxy::new(&conn).await.ok();

        if let Err(e) = proxy.claim_light().await {
            out.emit(AutoBacklightCommandOutput::Error(
                t!("error_claim_light", error = e.to_string()).to_string(),
            ));
            return;
        }

        // Used to skip ambient-driven brightness changes while the session is locked, so a
        // change in ambient light does not switch the keyboard backlight on behind the lock screen.
        let session = resolve_session_proxy(&conn).await;
        // Re-applies the ambient rules when the session unlocks, since light-level events that
        // arrived while locked were ignored and would otherwise not be reconsidered until the
        // ambient level next changes by more than the hysteresis.
        let mut lock_stream = match &session {
            Some(proxy) => Some(proxy.receive_locked_hint_changed().await),
            None => None,
        };

        let level_stream = proxy.receive_light_level_changed().await;
        let mut current_brightness: i32 = -1;
        let mut last_level: f64 = -100.0;

        match proxy.light_level().await {
            Ok(level) => {
                last_level = level;
                if !session_locked(session.as_ref()).await {
                    current_brightness = light_sensor_logic(
                        kbd_proxy.as_ref(),
                        level,
                        auto_brighten,
                        brighten_threshold,
                        auto_dim,
                        dim_threshold,
                        current_brightness,
                    )
                    .await;
                }
                out.emit(AutoBacklightCommandOutput::LuxUpdated(level));
            }
            Err(e) => tracing::warn!(
                "{}",
                t!("backlight_sensor_init_error", error = e.to_string())
            ),
        }

        tokio::pin!(level_stream);

        loop {
            tokio::select! {
                changed = rx.changed() => {
                    if changed.is_err() || !*rx.borrow() {
                        break;
                    }
                }
                changed_lock = async {
                    match lock_stream.as_mut() {
                        Some(s) => s.next().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match changed_lock {
                        Some(change) => {
                            // On unlock, re-evaluate the latest known ambient level. Reset the cached
                            // brightness to `-1` so the rules apply even if the lock screen changed the
                            // hardware brightness behind our back.
                            if matches!(change.get().await, Ok(false)) && last_level >= 0.0 {
                                current_brightness = light_sensor_logic(
                                    kbd_proxy.as_ref(),
                                    last_level,
                                    auto_brighten,
                                    brighten_threshold,
                                    auto_dim,
                                    dim_threshold,
                                    -1,
                                )
                                .await;
                            }
                        }
                        None => {
                            // Stream closed (e.g. logind restarted); stop polling to avoid spinning.
                            lock_stream = None;
                        }
                    }
                }
                maybe = level_stream.next() => {
                    if let Some(changed) = maybe {
                        match changed.get().await {
                            Ok(level) => {
                                if (level - last_level).abs() < 3.0 {
                                    continue;
                                }
                                last_level = level;
                                if !session_locked(session.as_ref()).await {
                                    current_brightness = light_sensor_logic(
                                        kbd_proxy.as_ref(),
                                        level,
                                        auto_brighten,
                                        brighten_threshold,
                                        auto_dim,
                                        dim_threshold,
                                        current_brightness,
                                    )
                                    .await;
                                }
                                out.emit(AutoBacklightCommandOutput::LuxUpdated(level));
                            }
                            Err(e) => tracing::warn!(
                                "{}",
                                t!("backlight_sensor_read_error", error = e.to_string())
                            ),
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        let _ = proxy.release_light().await;
    });

    tx
}
