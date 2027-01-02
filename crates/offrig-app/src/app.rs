//! The window. `State::apply` folds worker updates into plain data (unit tested);
//! `App::draw` renders it and turns clicks into worker commands (kittest tested).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText};
use offrig_core::config::{Config, Profile};
use offrig_core::cost::{self, Idle};
use offrig_core::guard::Check;
use offrig_core::ollama::{ChatCheck, Tag};
use offrig_core::remote::{GpuStat, PullState};
use offrig_core::runpod::{Account, GpuOffer, Pod};
use offrig_core::spec;
use offrig_core::watchdog::UnguardedPlan;

use crate::theme::{self, Palette, add_destructive_button};
use crate::worker::{self, Cmd, Outbox, Update, ZedStatus};

const LOG_CAP: usize = 400;
pub const MIN_AUTO_STOP_MINUTES: u32 = 5;

/// Non-color severity tier for remaining account runway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunwayTier {
    Critical,
    Low,
    Ok,
    Unlimited,
}

impl RunwayTier {
    pub fn from_hours(runway: Option<f64>) -> Self {
        match runway {
            None => Self::Unlimited,
            Some(h) if h < 2.0 => Self::Critical,
            Some(h) if h < 8.0 => Self::Low,
            Some(_) => Self::Ok,
        }
    }

    pub const fn badge(self) -> &'static str {
        match self {
            Self::Critical => "CRITICAL",
            Self::Low => "LOW",
            Self::Ok => "OK",
            Self::Unlimited => "UNLIMITED",
        }
    }

    pub const fn color(self, palette: Palette) -> Color32 {
        match self {
            Self::Critical => palette.bad,
            Self::Low => palette.warn,
            Self::Ok | Self::Unlimited => palette.ok,
        }
    }
}

/// Validate the auto-stop timeout input field.
pub fn parse_auto_stop_minutes(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "Enter an idle timeout of at least {MIN_AUTO_STOP_MINUTES} minutes."
        ));
    }
    match trimmed.parse::<u32>() {
        Ok(m) if m >= MIN_AUTO_STOP_MINUTES => Ok(m),
        Ok(_) => Err(format!(
            "Idle timeout must be at least {MIN_AUTO_STOP_MINUTES} minutes."
        )),
        Err(_) => Err(format!(
            "Enter a whole number of minutes (at least {MIN_AUTO_STOP_MINUTES})."
        )),
    }
}

fn set_accessible_label(resp: &egui::Response, label: impl Into<Box<str>>) {
    let label = label.into();
    resp.ctx.accesskit_node_builder(resp.id, |node| {
        node.set_label(label);
    });
}

fn set_accessible_value(resp: &egui::Response, value: impl Into<Box<str>>) {
    let value = value.into();
    resp.ctx.accesskit_node_builder(resp.id, |node| {
        node.set_value(value);
    });
}

fn mark_live(resp: &egui::Response, live: egui::accesskit::Live) {
    resp.ctx.accesskit_node_builder(resp.id, |node| {
        node.set_live(live);
    });
}

fn mark_described_by(resp: &egui::Response, id: egui::Id) {
    resp.ctx.accesskit_node_builder(resp.id, |node| {
        node.push_described_by(id.accesskit_id());
    });
}

fn mark_invalid(ctx: &egui::Context, id: egui::Id) {
    ctx.accesskit_node_builder(id, |node| {
        node.set_invalid(egui::accesskit::Invalid::True);
    });
}

fn set_accessible_expanded(resp: &egui::Response, expanded: bool) {
    resp.ctx.accesskit_node_builder(resp.id, |node| {
        node.set_expanded(expanded);
    });
}

fn mark_modal_dialog(ui: &egui::Ui, title_id: egui::Id) {
    ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
        node.set_role(egui::accesskit::Role::Dialog);
        node.set_modal();
        node.push_labelled_by(title_id.accesskit_id());
    });
}

fn mark_heading(resp: &egui::Response, level: usize) {
    resp.ctx.accesskit_node_builder(resp.id, |node| {
        if let Some(val) = node.value().map(str::to_owned) {
            node.set_label(val);
        }
        node.set_role(egui::accesskit::Role::Heading);
        node.set_level(level);
    });
}

fn accessible_heading(
    ui: &mut egui::Ui,
    text: impl Into<egui::RichText>,
    level: usize,
) -> egui::Response {
    let resp = ui.heading(text);
    mark_heading(&resp, level);
    resp
}

fn mark_table(ui: &egui::Ui, label: &str, rows: usize, cols: usize) {
    let label: Box<str> = label.into();
    ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
        node.set_role(egui::accesskit::Role::Table);
        node.set_label(label);
        node.set_row_count(rows);
        node.set_column_count(cols);
    });
}

fn mark_table_cell(
    resp: &egui::Response,
    role: egui::accesskit::Role,
    row: usize,
    col: usize,
) {
    resp.ctx.accesskit_node_builder(resp.id, |node| {
        if let Some(val) = node.value().map(str::to_owned) {
            node.set_label(val);
        }
        node.set_role(role);
        node.set_row_index(row);
        node.set_column_index(col);
    });
}

fn scroll_focused_into_view(ui: &mut egui::Ui, last_focused: Option<egui::Id>) {
    let Some(id) = ui.ctx().memory(|m| m.focused()) else {
        return;
    };
    if last_focused == Some(id) {
        return;
    }
    if let Some(resp) = ui.ctx().read_response(id)
        && ui.min_rect().intersects(resp.rect)
    {
        ui.scroll_to_rect(resp.rect, None);
        ui.ctx().request_repaint();
    }
}

fn accessible_collapsing<R>(
    ui: &mut egui::Ui,
    heading: impl Into<egui::WidgetText>,
    palette: Palette,
    add_body: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::CollapsingResponse<R> {
    let cr = ui.collapsing(heading, add_body);
    set_accessible_expanded(&cr.header_response, cr.body_returned.is_some());
    if cr.header_response.has_focus() {
        theme::draw_focus_ring(ui, cr.header_response.rect, palette);
    }
    cr
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveModal {
    Launch,
    Shutdown,
}

#[derive(Default)]
pub struct State {
    pub cfg: Option<Config>,
    pub account: Option<Account>,
    pub pods: Vec<Pod>,
    pub offers: HashMap<u32, Vec<GpuOffer>>,
    pub log: VecDeque<String>,
    pub error: Option<String>,
    pub busy: Option<String>,
    pub pulls: BTreeMap<String, PullState>,
    pub last_pull_completed: Option<String>,
    pub tunnel: bool,
    pub pod_models: Vec<Tag>,
    pub guard: Vec<Check>,
    pub check: Option<ChatCheck>,
    pub gpus: Vec<GpuStat>,
    pub idle: Option<Idle>,
    pub zed: ZedStatus,
    pub watchdog: Vec<UnguardedPlan>,
}

impl State {
    pub fn apply(&mut self, u: Update) {
        match u {
            Update::Config(c) => self.cfg = Some(*c),
            Update::Account(a) => self.account = Some(a),
            Update::Pods(p) => {
                self.pods = p;
                if self.current_pod().is_none() {
                    self.tunnel = false;
                    self.gpus.clear();
                    self.idle = None;
                    self.last_pull_completed = None;
                }
            }
            Update::Offers(n, o) => {
                self.offers.insert(n, o);
            }
            Update::Log(s) => self.push_log(s),
            Update::Error(e) => {
                self.push_log(format!("error: {e}"));
                self.error = Some(e);
            }
            Update::Busy(b) => self.busy = b,
            Update::Pull { model, state } => {
                if state == PullState::Done {
                    self.pulls.remove(&model);
                    self.last_pull_completed = Some(model);
                } else {
                    if self.last_pull_completed.as_deref() == Some(model.as_str()) {
                        self.last_pull_completed = None;
                    }
                    self.pulls.insert(model, state);
                }
            }
            Update::Tunnel(t) => self.tunnel = t,
            Update::PodModels(m) => self.pod_models = m,
            Update::Guard(g) => self.guard = g,
            Update::Check(c) => self.check = Some(c),
            Update::Gpu(g) => self.gpus = g,
            Update::Idle(i) => self.idle = Some(i),
            Update::Zed(z) => self.zed = z,
            Update::Watchdog(w) => self.watchdog = w,
        }
    }

    fn push_log(&mut self, s: String) {
        if self.log.len() >= LOG_CAP {
            self.log.pop_front();
        }
        self.log.push_back(s);
    }

    pub fn active_profile(&self) -> Option<&Profile> {
        self.cfg.as_ref()?.active().ok()
    }

    /// The live pod of the active profile.
    pub fn current_pod(&self) -> Option<&Pod> {
        let name = spec::pod_name(self.cfg.as_ref()?, self.active_profile()?);
        self.pods
            .iter()
            .find(|p| p.name == name && p.desired_status != "TERMINATED")
    }

    /// The cheapest offer that matches the profile's GPU list and count right now.
    pub fn best_offer(&self, p: &Profile) -> Option<&GpuOffer> {
        self.offers
            .get(&p.gpu_count)?
            .iter()
            .filter(|o| p.gpu_type_ids.contains(&o.id) && o.price_per_hr.is_some())
            .min_by(|a, b| {
                a.price_per_hr
                    .unwrap_or(f64::MAX)
                    .total_cmp(&b.price_per_hr.unwrap_or(f64::MAX))
            })
    }

    pub fn runway_with(&self, extra: f64) -> Option<f64> {
        self.account.as_ref()?.runway_hours(extra)
    }

    pub fn pod_session_cost(&self, now_unix: i64) -> Option<f64> {
        let p = self.current_pod()?;
        let t = cost::parse_timestamp(p.last_started_at.as_deref()?)?;
        Some(cost::session_cost(p.cost_per_hr, t, now_unix))
    }
}

/// Whether the profile's largest model fits the offer's VRAM with room for its cache.
pub fn fits(p: &Profile, offer: &GpuOffer) -> bool {
    let largest = p.models.iter().map(|m| m.size_gb).fold(0.0, f64::max);
    largest * 1.15 <= f64::from(offer.total_vram_gb())
}

pub fn money(v: f64) -> String {
    format!("${v:.2}")
}

pub fn hours(h: Option<f64>) -> String {
    match h {
        None => "unlimited".into(),
        Some(h) if h >= 48.0 => format!("{:.1} days", h / 24.0),
        Some(h) => format!("{h:.1} h"),
    }
}

#[derive(Default)]
struct Ui {
    pull_input: String,
    default_model: Option<String>,
    confirm_launch: bool,
    launch_override: bool,
    confirm_shutdown: bool,
    confirm_close: bool,
    allow_close: bool,
    auto_stop_input: String,
    auto_stop_error: Option<String>,
    active_modal: Option<ActiveModal>,
    modal_return_focus: Option<egui::Id>,
    pending_focus_restore: Option<egui::Id>,
    log_unpinned: bool,
    last_focused: Option<egui::Id>,
    zed_combo_was_open: bool,
}

pub struct App {
    cmd: Sender<Cmd>,
    upd: Receiver<Update>,
    out: Outbox,
    /// Shared with the worker: stops a wait for GPUs while the worker is busy.
    cancel: Arc<AtomicBool>,
    pub st: State,
    ui: Ui,
}

impl App {
    pub fn new(
        cmd: Sender<Cmd>,
        upd: Receiver<Update>,
        out: Outbox,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self {
            cmd,
            upd,
            out,
            cancel,
            st: State::default(),
            ui: Ui::default(),
        }
    }

    fn send(&self, c: Cmd) {
        // The worker only stops when the app does.
        let _ = self.cmd.send(c);
    }

    pub(crate) fn drain(&mut self) {
        while let Ok(u) = self.upd.try_recv() {
            self.st.apply(u);
        }
    }

    pub fn draw(&mut self, root: &mut egui::Ui) {
        self.drain();
        let ctx = root.ctx().clone();
        ctx.all_styles_mut(theme::configure_style);
        theme::configure_style(root.style_mut());
        ctx.request_repaint_after(Duration::from_secs(1));
        self.handle_close(&ctx);
        if self.active_modal().is_none()
            && let Some(return_id) = self.ui.pending_focus_restore
        {
            if ctx.memory(|m| m.top_modal_layer()).is_none() {
                ctx.memory_mut(|m| m.request_focus(return_id));
                self.ui.pending_focus_restore = None;
            } else {
                ctx.request_repaint();
            }
        }
        let last_focused = self.ui.last_focused;
        egui::Panel::top("top").show(root, |ui| self.top_bar(ui));
        egui::Panel::bottom("log")
            .resizable(true)
            .default_size(150.0)
            .show(root, |ui| self.log_panel(ui));
        egui::Panel::left("profiles")
            .resizable(true)
            .default_size(360.0)
            .show(root, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("profiles_scroll")
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                    .show(ui, |ui| {
                        self.profiles_panel(ui);
                        scroll_focused_into_view(ui, last_focused);
                    });
            });
        egui::CentralPanel::default().show(root, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("pod_scroll")
                .show(ui, |ui| {
                    self.pod_panel(ui);
                    scroll_focused_into_view(ui, last_focused);
                });
        });
        self.modals(&ctx);
        self.ui.last_focused = ctx.memory(|m| m.focused());
    }

    fn active_modal(&self) -> Option<ActiveModal> {
        if self.ui.confirm_launch {
            Some(ActiveModal::Launch)
        } else if self.ui.confirm_shutdown || self.ui.confirm_close {
            Some(ActiveModal::Shutdown)
        } else {
            None
        }
    }

    fn handle_close(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested())
            && self.st.current_pod().is_some()
            && !self.ui.allow_close
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.ui.modal_return_focus = ctx.memory(|m| m.focused());
            self.ui.confirm_close = true;
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let palette = Palette::for_ui(ui);
        ui.horizontal_wrapped(|ui| {
            accessible_heading(ui, "offrig", 1);
            ui.separator();
            match &self.st.account {
                Some(a) => {
                    ui.label(format!("Balance {}", money(a.client_balance)));
                    ui.label(format!("Spending {}/hr", money(a.current_spend_per_hr)));
                    let runway = a.runway_hours(0.0);
                    let tier = RunwayTier::from_hours(runway);
                    ui.label(
                        RichText::new(format!("Runway {} [{}]", hours(runway), tier.badge()))
                            .color(tier.color(palette)),
                    );
                }
                None => {
                    ui.label("Reading the account…");
                }
            }
            if let Some(b) = self.st.busy.clone() {
                ui.separator();
                let spinner = ui.spinner();
                let busy_label = ui.label(&b);
                let spinner = spinner.labelled_by(busy_label.id);
                set_accessible_label(&spinner, format!("In progress: {b}"));
                mark_live(&busy_label, egui::accesskit::Live::Polite);
                // Only a launch can be waiting for GPUs; nothing is rented yet then.
                if b.starts_with("Launching") && ui.button("Cancel launch").clicked() {
                    self.cancel.store(true, Ordering::SeqCst);
                }
            }
            if ui.button("Refresh").clicked() {
                self.send(Cmd::Refresh);
            }
        });
        if let Some(e) = self.st.error.clone() {
            ui.horizontal_wrapped(|ui| {
                let err_resp = ui.label(RichText::new(format!("Error: {e}")).color(palette.bad));
                mark_live(&err_resp, egui::accesskit::Live::Assertive);
                if ui.button("Dismiss").clicked() {
                    self.st.error = None;
                }
            });
        }
        for w in &self.st.watchdog {
            let alert_resp = ui.label(
                RichText::new(format!(
                    "Watchdog not guarding: {} plan {} ({}) — {}",
                    w.project, w.plan_id, w.profile, w.error
                ))
                .color(palette.bad),
            );
            mark_live(&alert_resp, egui::accesskit::Live::Assertive);
        }
    }

    fn log_panel(&mut self, ui: &mut egui::Ui) {
        let palette = Palette::for_ui(ui);
        let heading = ui.label(RichText::new("Activity").strong());
        mark_heading(&heading, 2);
        let scroll_out = egui::ScrollArea::vertical()
            .id_salt("activity_log_scroll")
            .stick_to_bottom(!self.ui.log_unpinned)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for line in &self.st.log {
                    let color = if line.starts_with("error:") {
                        palette.bad
                    } else {
                        ui.visuals().text_color()
                    };
                    ui.label(RichText::new(line).monospace().color(color));
                }
            });
        let log_region = ui.interact(
            scroll_out.inner_rect,
            ui.id().with("activity_log_region"),
            egui::Sense::click(),
        );
        ui.ctx().accesskit_node_builder(log_region.id, |node| {
            node.set_role(egui::accesskit::Role::Log);
            node.set_label("Activity log");
        });
        if log_region.clicked() {
            log_region.request_focus();
        }
        if log_region.has_focus() {
            theme::draw_focus_ring(ui, scroll_out.inner_rect, palette);
            let max_offset =
                (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0);
            let line_step = 24.0;
            let page_step = (scroll_out.inner_rect.height() - line_step).max(line_step);
            let mut next_y = None;
            ui.input_mut(|i| {
                if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                    next_y = Some((scroll_out.state.offset.y + line_step).clamp(0.0, max_offset));
                } else if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                    next_y = Some((scroll_out.state.offset.y - line_step).clamp(0.0, max_offset));
                } else if i.consume_key(egui::Modifiers::NONE, egui::Key::PageDown) {
                    next_y = Some((scroll_out.state.offset.y + page_step).clamp(0.0, max_offset));
                } else if i.consume_key(egui::Modifiers::NONE, egui::Key::PageUp) {
                    next_y = Some((scroll_out.state.offset.y - page_step).clamp(0.0, max_offset));
                } else if i.consume_key(egui::Modifiers::NONE, egui::Key::Home) {
                    next_y = Some(0.0);
                } else if i.consume_key(egui::Modifiers::NONE, egui::Key::End) {
                    next_y = Some(max_offset);
                }
            });
            if let Some(y) = next_y {
                let mut state = scroll_out.state;
                state.offset.y = y;
                state.store(ui.ctx(), scroll_out.id);
                self.ui.log_unpinned = y < max_offset - 1.0;
                ui.ctx().request_repaint();
            }
        }
    }

    fn profiles_panel(&mut self, ui: &mut egui::Ui) {
        let palette = Palette::for_ui(ui);
        let profiles_heading = accessible_heading(ui, "Profiles", 2);
        let Some(cfg) = self.st.cfg.clone() else {
            ui.label("Loading…");
            return;
        };
        let mut chosen = cfg.active_profile.clone();
        ui.scope(|ui| {
            ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
                node.set_role(egui::accesskit::Role::RadioGroup);
                node.push_labelled_by(profiles_heading.id.accesskit_id());
            });
            for p in &cfg.profiles {
                ui.radio_value(
                    &mut chosen,
                    p.name.clone(),
                    format!("{} ({:?})", p.name, p.tier),
                );
            }
        });
        if chosen != cfg.active_profile {
            self.send(Cmd::SetProfile(chosen));
        }
        ui.separator();
        let Some(p) = self.st.active_profile().cloned() else {
            return;
        };
        let profile_rows = 5 + p.gpu_type_ids.len();
        ui.scope(|ui| {
            mark_table(ui, "Profile details", profile_rows, 2);
            egui::Grid::new("profile").num_columns(2).show(ui, |ui| {
                let mut row = 0;
                let k = ui.label("GPUs");
                let v = ui.label(format!("{} × first free of:", p.gpu_count));
                mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                ui.end_row();
                row += 1;
                for g in &p.gpu_type_ids {
                    let k = ui.label("");
                    let v = ui.label(g.trim_start_matches("NVIDIA "));
                    mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                    mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                    ui.end_row();
                    row += 1;
                }
                let k = ui.label("Models");
                let v = ui.label(
                    p.models
                        .iter()
                        .map(|m| format!("{} ({:.0} GB)", m.name, m.size_gb))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                ui.end_row();
                row += 1;
                let k = ui.label("Context");
                let v = ui.label(format!("{} tokens", p.context_length));
                mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                ui.end_row();
                row += 1;
                let k = ui.label("If no GPUs");
                let v = ui.label(if p.wait_for_gpu_minutes > 0 {
                    format!(
                        "wait up to {} min (nothing rented while waiting)",
                        p.wait_for_gpu_minutes
                    )
                } else {
                    "fail at once".to_string()
                });
                mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                ui.end_row();
                row += 1;
                let k = ui.label("Storage");
                let v = ui.label(match &p.network_volume_id {
                    Some(v) => format!("network volume {v} (kept between pods)"),
                    None => format!("{} GB pod disk (deleted with the pod)", p.volume_gb),
                });
                mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                ui.end_row();
            });
        });
        ui.separator();
        match self.st.best_offer(&p) {
            Some(o) => {
                let price = o.price_per_hr.unwrap_or(0.0);
                ui.label(format!(
                    "Cheapest free match: {} × {} at {}/hr",
                    p.gpu_count,
                    o.id.trim_start_matches("NVIDIA "),
                    money(price)
                ));
                let fit = fits(&p, o);
                ui.label(
                    RichText::new(format!(
                        "[{}] {} GB VRAM: {}",
                        if fit { "OK" } else { "WARN" },
                        o.total_vram_gb(),
                        if fit {
                            "the largest model fits"
                        } else {
                            "the largest model may not fit"
                        }
                    ))
                    .color(if fit { palette.ok } else { palette.warn }),
                );
                ui.label(format!(
                    "Runway with this pod: {}",
                    hours(self.st.runway_with(price))
                ));
            }
            None => {
                ui.label(
                    RichText::new(format!(
                        "Warning: No listed GPU has {} free right now; RunPod may refuse the pod.",
                        p.gpu_count
                    ))
                    .color(palette.warn),
                );
            }
        }
        ui.add_space(6.0);
        let can_launch = self.st.current_pod().is_none()
            && self.st.busy.is_none()
            && self.st.watchdog.is_empty()
            && !self
                .st
                .error
                .as_deref()
                .is_some_and(|e| e.contains("missing API key"));
        let launch_btn = ui.add_enabled(
            can_launch,
            egui::Button::new(RichText::new("Launch pod").strong()),
        );
        if launch_btn.clicked() {
            self.ui.confirm_launch = true;
            self.ui.launch_override = false;
            self.ui.modal_return_focus = Some(launch_btn.id);
        }
        ui.separator();
        accessible_collapsing(ui, "GPU market", palette, |ui| {
            if let Some(offers) = self.st.offers.get(&p.gpu_count) {
                let priced: Vec<&GpuOffer> = offers
                    .iter()
                    .filter(|o| o.price_per_hr.is_some())
                    .collect();
                ui.scope(|ui| {
                    mark_table(ui, "GPU market offers", 1 + priced.len(), 3);
                    egui::Grid::new("market").striped(true).show(ui, |ui| {
                        let h0 = ui.label(RichText::new(format!("GPU ×{}", p.gpu_count)).strong());
                        let h1 = ui.label(RichText::new("VRAM").strong());
                        let h2 = ui.label(RichText::new("$/hr").strong());
                        mark_table_cell(&h0, egui::accesskit::Role::ColumnHeader, 0, 0);
                        mark_table_cell(&h1, egui::accesskit::Role::ColumnHeader, 0, 1);
                        mark_table_cell(&h2, egui::accesskit::Role::ColumnHeader, 0, 2);
                        ui.end_row();
                        for (idx, o) in priced.iter().enumerate() {
                            let row = idx + 1;
                            let listed = p.gpu_type_ids.contains(&o.id);
                            let short_name = o.id.trim_start_matches("NVIDIA ");
                            let name = if listed {
                                RichText::new(format!("{short_name} [Active]")).strong()
                            } else {
                                RichText::new(short_name)
                            };
                            let c0 = ui.label(name);
                            let c1 = ui.label(format!("{} GB", o.total_vram_gb()));
                            let c2 = ui.label(o.price_per_hr.map(money).unwrap_or_default());
                            mark_table_cell(&c0, egui::accesskit::Role::RowHeader, row, 0);
                            mark_table_cell(&c1, egui::accesskit::Role::Cell, row, 1);
                            mark_table_cell(&c2, egui::accesskit::Role::Cell, row, 2);
                            ui.end_row();
                        }
                    });
                });
            }
        });
        accessible_collapsing(ui, "Auto-stop", palette, |ui| {
            let current = cfg.auto_stop_idle_minutes;
            let auto_stop_status = ui.label(match current {
                Some(m) => format!("Terminate the pod after {m} minutes with every GPU idle."),
                None => "Off: the pod runs until you shut it down.".into(),
            });
            mark_live(&auto_stop_status, egui::accesskit::Live::Polite);
            let hint_resp = ui.label(
                RichText::new(format!(
                    "Enter a whole number of minutes (minimum {MIN_AUTO_STOP_MINUTES})."
                ))
                .color(palette.secondary),
            );
            let mut edit_id = None;
            ui.horizontal_wrapped(|ui| {
                let label_resp = ui.label("Auto-stop minutes:");
                let edit = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.ui.auto_stop_input)
                            .desired_width(88.0)
                            .hint_text("e.g. 30"),
                    )
                    .labelled_by(label_resp.id);
                mark_described_by(&edit, hint_resp.id);
                edit_id = Some(edit.id);
                if edit.changed() {
                    self.ui.auto_stop_error = None;
                }
                let enter_submit =
                    edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Set").clicked() || enter_submit {
                    match parse_auto_stop_minutes(&self.ui.auto_stop_input) {
                        Ok(m) => {
                            self.ui.auto_stop_error = None;
                            self.send(Cmd::SetAutoStop(Some(m)));
                        }
                        Err(msg) => {
                            self.ui.auto_stop_error = Some(msg);
                        }
                    }
                }
                if ui.button("Off").clicked() {
                    self.ui.auto_stop_error = None;
                    self.send(Cmd::SetAutoStop(None));
                }
            });
            if let Some(err) = self.ui.auto_stop_error.clone() {
                let err_resp = ui.label(RichText::new(format!("Error: {err}")).color(palette.bad));
                mark_live(&err_resp, egui::accesskit::Live::Assertive);
                if let Some(id) = edit_id {
                    ui.ctx().accesskit_node_builder(id, |node| {
                        node.push_described_by(err_resp.id.accesskit_id());
                    });
                    mark_invalid(ui.ctx(), id);
                }
            }
        });
    }

    fn pod_panel(&mut self, ui: &mut egui::Ui) {
        let palette = Palette::for_ui(ui);
        let Some(pod) = self.st.current_pod().cloned() else {
            accessible_heading(ui, "No pod running", 2);
            ui.label("Pick a profile and launch it. Models then run on RunPod, and Zed reaches them only through offrig's tunnel.");
            let others: Vec<&Pod> = self
                .st
                .pods
                .iter()
                .filter(|p| !p.name.starts_with("offrig-"))
                .collect();
            if !others.is_empty() {
                ui.separator();
                ui.label(
                    RichText::new("Other pods on the account (offrig leaves these alone)")
                        .color(palette.secondary),
                );
                for p in others {
                    ui.label(format!(
                        "{} — {} — {}/hr",
                        p.name,
                        p.desired_status,
                        money(p.cost_per_hr)
                    ));
                }
            }
            return;
        };
        accessible_heading(ui, format!("{} ({})", pod.name, pod.id), 2);
        let pod_rows =
            5 + usize::from(!self.st.gpus.is_empty()) + usize::from(self.st.idle.is_some());
        ui.scope(|ui| {
            mark_table(ui, "Pod details", pod_rows, 2);
            egui::Grid::new("pod").num_columns(2).show(ui, |ui| {
                let mut row = 0;
                let k = ui.label("Status");
                let v = ui.label(&pod.desired_status);
                mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                ui.end_row();
                row += 1;
                let k = ui.label("GPU");
                let v = ui.label(format!(
                    "{} × {}",
                    pod.gpu_count.max(1),
                    pod.gpu_type().unwrap_or("?")
                ));
                mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                ui.end_row();
                row += 1;
                let k = ui.label("Cost");
                let v = ui.label(format!(
                    "{}/hr, {} since start",
                    money(pod.cost_per_hr),
                    self.st
                        .pod_session_cost(cost::now_unix())
                        .map(money)
                        .unwrap_or_else(|| "?".into())
                ));
                mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                ui.end_row();
                row += 1;
                let k = ui.label("SSH");
                let v = ui.label(
                    pod.ssh_endpoint()
                        .map_or("not yet".into(), |(h, p)| format!("{h}:{p}")),
                );
                mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                ui.end_row();
                row += 1;
                let k = ui.label("Tunnel");
                let port = self.st.cfg.as_ref().map_or(0, |c| c.tunnel_port);
                let tunnel_resp = ui.label(if self.st.tunnel {
                    RichText::new(format!("open on 127.0.0.1:{port}")).color(palette.ok)
                } else {
                    RichText::new("closed: Zed's pod models are unreachable").color(palette.warn)
                });
                mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                mark_table_cell(&tunnel_resp, egui::accesskit::Role::Cell, row, 1);
                mark_live(&tunnel_resp, egui::accesskit::Live::Polite);
                ui.end_row();
                row += 1;
                if !self.st.gpus.is_empty() {
                    let k = ui.label("GPU load");
                    let v = ui.label(
                        self.st
                            .gpus
                            .iter()
                            .map(|g| {
                                format!(
                                    "#{} {}% · {:.0}/{:.0} GB",
                                    g.index,
                                    g.util_pct,
                                    g.mem_used_mb as f64 / 1024.0,
                                    g.mem_total_mb as f64 / 1024.0
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                    mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                    mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                    ui.end_row();
                    row += 1;
                }
                if let Some(i) = self.st.idle {
                    let k = ui.label("Idle");
                    let v = ui.label(match i {
                        Idle::Busy => "busy".to_string(),
                        Idle::Idle(d) => format!("idle {} min", d.as_secs() / 60),
                        Idle::Stop => "idle limit reached".to_string(),
                        Idle::Unknown => "no GPU reading".to_string(),
                    });
                    mark_table_cell(&k, egui::accesskit::Role::RowHeader, row, 0);
                    mark_table_cell(&v, egui::accesskit::Role::Cell, row, 1);
                    ui.end_row();
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            let busy = self.st.busy.is_some();
            if self.st.tunnel {
                if ui.button("Close tunnel").clicked() {
                    self.send(Cmd::CloseTunnel);
                }
            } else if ui
                .add_enabled(!busy, egui::Button::new("Open tunnel"))
                .clicked()
            {
                self.send(Cmd::OpenTunnel);
            }
            if ui.button("Open /workspace in Zed").clicked() {
                self.send(Cmd::OpenZedRemote);
            }
            let shutdown_btn = add_destructive_button(ui, "Shut down", palette);
            if shutdown_btn.clicked() {
                self.ui.confirm_shutdown = true;
                self.ui.modal_return_focus = Some(shutdown_btn.id);
            }
        });

        ui.separator();
        accessible_heading(ui, "Models on the pod", 3);
        if self.st.pod_models.is_empty() {
            ui.label(RichText::new("Open the tunnel to list them.").color(palette.secondary));
        }
        for m in self.st.pod_models.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "{}  ({:.1} GB, {} {})",
                    m.name,
                    m.size as f64 / 1e9,
                    m.details.parameter_size,
                    m.details.quantization_level
                ));
                let test_btn = ui.add_enabled(
                    self.st.busy.is_none() && self.st.tunnel,
                    egui::Button::new("Test"),
                );
                set_accessible_label(&test_btn, format!("Test {}", m.name));
                if test_btn.clicked() {
                    self.send(Cmd::Check(m.name.clone()));
                }
            });
        }
        for (model, state) in &self.st.pulls {
            match state {
                PullState::Running {
                    status,
                    completed,
                    total,
                } if *total > 0 => {
                    let frac = *completed as f32 / *total as f32;
                    ui.add(theme::progress_bar(
                        frac,
                        format!(
                            "{model}: {:.1} / {:.1} GB ({status})",
                            *completed as f64 / 1e9,
                            *total as f64 / 1e9
                        ),
                        palette,
                    ));
                }
                PullState::Running { status, .. } => {
                    ui.label(format!("{model}: {status}"));
                }
                PullState::Failed(e) => {
                    let fail_resp = ui
                        .label(RichText::new(format!("Failed — {model}: {e}")).color(palette.bad));
                    mark_live(&fail_resp, egui::accesskit::Live::Assertive);
                }
                PullState::NotStarted | PullState::Done => {}
            }
        }
        if let Some(model) = &self.st.last_pull_completed {
            let done_resp =
                ui.label(RichText::new(format!("Finished pulling {model}.")).color(palette.ok));
            mark_live(&done_resp, egui::accesskit::Live::Polite);
        }
        ui.horizontal_wrapped(|ui| {
            let pull_label = ui.label("Pull model:");
            let pull_edit = ui
                .add(
                    egui::TextEdit::singleline(&mut self.ui.pull_input)
                        .hint_text("e.g. gpt-oss:120b"),
                )
                .labelled_by(pull_label.id);
            let name = self.ui.pull_input.trim().to_string();
            let can_pull = !name.is_empty() && self.st.busy.is_none();
            let enter_submit =
                pull_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let clicked = ui
                .add_enabled(can_pull, egui::Button::new("Pull"))
                .clicked();
            if can_pull && (clicked || enter_submit) {
                self.send(Cmd::Pull(name));
                self.ui.pull_input.clear();
            }
        });
        if let Some(c) = &self.st.check {
            let check_resp = ui.label(
                RichText::new(format!(
                    "{}: answered in {:.1}s over {} streamed chunks; tool call: {}",
                    c.model,
                    c.seconds,
                    c.streamed_chunks,
                    c.tool_call.as_deref().unwrap_or("none")
                ))
                .color(if c.tool_call.is_some() {
                    palette.ok
                } else {
                    palette.warn
                }),
            );
            mark_live(&check_resp, egui::accesskit::Live::Polite);
        }

        ui.separator();
        accessible_heading(ui, "Zed", 3);
        let provider = self
            .st
            .cfg
            .as_ref()
            .map_or("offrig".into(), |c| c.zed_provider.clone());
        let zed_provider_resp = if self.st.zed.provider_models.is_empty() {
            ui.label(
                RichText::new("offrig's provider is not in Zed's settings yet.")
                    .color(palette.warn),
            )
        } else {
            ui.label(format!(
                "Provider \"{provider}\" offers: {}",
                self.st.zed.provider_models.join(", ")
            ))
        };
        mark_live(&zed_provider_resp, egui::accesskit::Live::Polite);
        let zed_default_resp = ui.label(match &self.st.zed.default {
            Some(d) => format!("Zed's default agent model: {} / {}", d.provider, d.model),
            None => "Zed has no default agent model set.".into(),
        });
        mark_live(&zed_default_resp, egui::accesskit::Live::Polite);
        if !self.st.zed.key_env {
            ui.label(
                RichText::new(format!(
                    "{} is not set yet; offrig sets it when it writes the provider. Restart Zed once afterwards.",
                    offrig_core::zed::api_key_env_name(&provider)
                ))
                .color(palette.warn),
            );
        }
        ui.horizontal_wrapped(|ui| {
            let names: Vec<String> = self
                .st
                .active_profile()
                .map(|p| p.models.iter().map(|m| m.name.clone()).collect())
                .unwrap_or_default();
            let mut picked = false;
            let combo = egui::ComboBox::new("default_model", "Default Zed model")
                .selected_text(
                    self.ui
                        .default_model
                        .clone()
                        .unwrap_or_else(|| "keep Zed's default".into()),
                )
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_value(&mut self.ui.default_model, None, "keep Zed's default")
                        .clicked()
                    {
                        picked = true;
                        ui.close();
                    }
                    for n in names {
                        if ui
                            .selectable_value(&mut self.ui.default_model, Some(n.clone()), n)
                            .clicked()
                        {
                            picked = true;
                            ui.close();
                        }
                    }
                });
            let combo_open = egui::ComboBox::is_open(ui.ctx(), combo.response.id) && !picked;
            set_accessible_expanded(&combo.response, combo_open);
            let pointer_interacted =
                ui.input(|i| i.pointer.any_pressed() || i.pointer.any_released());
            if picked || (self.ui.zed_combo_was_open && !combo_open && !pointer_interacted) {
                combo.response.request_focus();
            }
            self.ui.zed_combo_was_open = combo_open;
            if ui
                .add_enabled(
                    self.st.busy.is_none(),
                    egui::Button::new("Write Zed provider"),
                )
                .clicked()
            {
                self.send(Cmd::ConfigureZed {
                    default_model: self.ui.default_model.clone(),
                });
            }
            if ui.button("Remove from Zed").clicked() {
                self.send(Cmd::RemoveZed);
            }
        });

        ui.separator();
        ui.horizontal_wrapped(|ui| {
            accessible_heading(ui, "Never on this GPU", 3);
            if ui
                .add_enabled(self.st.busy.is_none(), egui::Button::new("Run checks"))
                .clicked()
            {
                self.send(Cmd::Guard);
            }
        });
        if self.st.guard.is_empty() {
            ui.label(RichText::new("Not run yet.").color(palette.secondary));
        } else {
            let passed = self.st.guard.iter().filter(|c| c.ok).count();
            let total = self.st.guard.len();
            let summary = ui.label(
                RichText::new(format!("Guard checks finished: {passed} of {total} passed.")).color(
                    if passed == total {
                        palette.ok
                    } else {
                        palette.bad
                    },
                ),
            );
            mark_live(&summary, egui::accesskit::Live::Polite);
        }
        for c in &self.st.guard {
            ui.horizontal_wrapped(|ui| {
                let (badge_text, a11y_text, color) = if c.ok {
                    ("✔ Pass", "Pass", palette.ok)
                } else {
                    ("✖ Fail", "Fail", palette.bad)
                };
                let badge = ui.label(RichText::new(badge_text).color(color).strong());
                set_accessible_value(&badge, a11y_text);
                ui.label(RichText::new(c.name).strong());
                ui.label(RichText::new(&c.detail).color(palette.secondary));
            });
        }
    }

    fn modals(&mut self, ctx: &egui::Context) {
        let opening = self.active_modal();
        let just_opened = opening.is_some() && self.ui.active_modal != opening;

        if self.ui.confirm_launch {
            let p = self.st.active_profile().cloned();
            let offer = p.as_ref().and_then(|p| self.st.best_offer(p)).cloned();
            let r = egui::Modal::new(egui::Id::new("confirm_launch")).show(ctx, |ui| {
                let palette = Palette::for_ui(ui);
                let title_resp = accessible_heading(ui, "Launch pod?", 2);
                mark_modal_dialog(ui, title_resp.id);
                let Some(p) = p else {
                    ui.label("No active profile is selected.");
                    let close_btn = ui.button("Close");
                    if just_opened {
                        close_btn.request_focus();
                    }
                    if close_btn.clicked() {
                        self.ui.confirm_launch = false;
                    }
                    return;
                };
                let price = offer.as_ref().and_then(|o| o.price_per_hr).unwrap_or(0.0);
                let runway = self.st.runway_with(price);
                ui.label(format!(
                    "{}: {} × {} at about {}/hr.",
                    p.name,
                    p.gpu_count,
                    offer
                        .as_ref()
                        .map_or("first free listed GPU", |o| o.id.as_str()),
                    money(price)
                ));
                ui.label(format!(
                    "Downloads about {:.0} GB of models on the pod.",
                    p.total_model_gb()
                ));
                ui.label(format!("Runway with this pod: {}.", hours(runway)));
                let low = runway.is_some_and(|h| h < 1.0);
                if low {
                    ui.label(
                        RichText::new(
                            "Warning: Under an hour of runway. At zero RunPod stops every pod on the account, including ones offrig does not manage.",
                        )
                        .color(palette.bad),
                    );
                    ui.checkbox(&mut self.ui.launch_override, "Launch anyway");
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(!low || self.ui.launch_override, egui::Button::new("Launch"))
                        .clicked()
                    {
                        self.send(Cmd::Launch);
                        self.ui.confirm_launch = false;
                    }
                    let cancel_btn = ui.button("Cancel");
                    if just_opened {
                        cancel_btn.request_focus();
                    }
                    if cancel_btn.clicked() {
                        self.ui.confirm_launch = false;
                    }
                });
            });
            if r.should_close() {
                self.ui.confirm_launch = false;
            }
        }
        if self.ui.confirm_shutdown || self.ui.confirm_close {
            let closing = self.ui.confirm_close;
            let pod = self.st.current_pod().cloned();
            let r = egui::Modal::new(egui::Id::new("confirm_shutdown")).show(ctx, |ui| {
                let palette = Palette::for_ui(ui);
                let Some(pod) = pod else {
                    let title_resp = ui.label("The pod is already gone.");
                    mark_modal_dialog(ui, title_resp.id);
                    let ok_btn = ui.button("OK");
                    if just_opened {
                        ok_btn.request_focus();
                    }
                    if ok_btn.clicked() {
                        self.ui.confirm_shutdown = false;
                        if closing {
                            self.ui.allow_close = true;
                            self.ui.confirm_close = false;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                    return;
                };
                let title_resp = accessible_heading(
                    ui,
                    if closing {
                        "The pod is still running"
                    } else {
                        "Shut down the pod?"
                    },
                    2,
                );
                mark_modal_dialog(ui, title_resp.id);
                ui.label(format!(
                    "{} costs {}/hr while it runs.",
                    pod.name,
                    money(pod.cost_per_hr)
                ));
                ui.label(if pod.network_volume_id.is_some() {
                    "Terminating keeps the models on the network volume."
                } else {
                    "Terminating deletes the pod disk and the models pulled onto it."
                });
                ui.horizontal_wrapped(|ui| {
                    if add_destructive_button(ui, "Terminate", palette).clicked() {
                        // Close the tunnel on purpose first, so the supervisor does
                        // not try to reopen it to a pod that is going away.
                        self.send(Cmd::CloseTunnel);
                        worker::shutdown_now(pod.clone(), self.out.clone());
                        self.ui.confirm_shutdown = false;
                        if closing {
                            self.ui.allow_close = true;
                            self.ui.confirm_close = false;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                    if closing && ui.button("Keep it running and quit").clicked() {
                        self.ui.allow_close = true;
                        self.ui.confirm_close = false;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    let cancel_btn = ui.button("Cancel");
                    if just_opened {
                        cancel_btn.request_focus();
                    }
                    if cancel_btn.clicked() {
                        self.ui.confirm_shutdown = false;
                        self.ui.confirm_close = false;
                    }
                });
            });
            if r.should_close() {
                self.ui.confirm_shutdown = false;
                self.ui.confirm_close = false;
            }
        }

        let still_open = self.active_modal();
        if self.ui.active_modal.is_some()
            && still_open.is_none()
            && let Some(return_id) = self.ui.modal_return_focus.take()
        {
            self.ui.pending_focus_restore = Some(return_id);
            ctx.request_repaint();
        }
        self.ui.active_modal = still_open;
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn pod(name: &str) -> Pod {
        serde_json::from_value(serde_json::json!({
            "id": "abc", "name": name, "desiredStatus": "RUNNING", "costPerHr": 1.59,
            "publicIp": "1.2.3.4", "portMappings": {"22": 2222}, "ports": ["22/tcp"],
            "lastStartedAt": "2026-10-02 16:00:00.000 +0000 UTC", "gpuCount": 1,
            "machine": {"gpuTypeId": "NVIDIA A100-SXM4-80GB"}
        }))
        .expect("pod json")
    }

    fn offer(id: &str, mem: u32, price: Option<f64>) -> GpuOffer {
        GpuOffer {
            id: id.into(),
            display_name: id.into(),
            memory_gb: mem,
            gpu_count: 1,
            price_per_hr: price,
            stock: None,
            cuda: Vec::new(),
        }
    }

    fn state() -> State {
        let mut s = State::default();
        s.apply(Update::Config(Box::default()));
        s.apply(Update::Account(Account {
            client_balance: 13.4,
            current_spend_per_hr: 0.8,
            spend_limit: None,
        }));
        s
    }

    #[test]
    fn current_pod_matches_the_active_profile_only() {
        let mut s = state();
        s.apply(Update::Pods(vec![
            pod("ai-playtest-personas"),
            pod("offrig-small"),
        ]));
        assert!(
            s.current_pod().is_none(),
            "medium is active; small's pod is not it"
        );
        s.apply(Update::Pods(vec![pod("offrig-medium")]));
        assert_eq!(
            s.current_pod().map(|p| p.name.as_str()),
            Some("offrig-medium")
        );
    }

    #[test]
    fn losing_the_pod_clears_tunnel_and_gpu_state() {
        let mut s = state();
        s.apply(Update::Pods(vec![pod("offrig-medium")]));
        s.apply(Update::Tunnel(true));
        s.apply(Update::Idle(Idle::Busy));
        s.apply(Update::Pods(vec![]));
        assert!(!s.tunnel);
        assert!(s.idle.is_none());
    }

    #[test]
    fn best_offer_is_cheapest_free_listed_gpu() {
        let mut s = state();
        s.apply(Update::Offers(
            1,
            vec![
                offer("NVIDIA A40", 48, Some(0.49)),
                offer("NVIDIA H100 80GB HBM3", 80, Some(3.49)),
                offer("NVIDIA A100-SXM4-80GB", 80, Some(1.59)),
                offer("NVIDIA A100 80GB PCIe", 80, None),
            ],
        ));
        let p = s.active_profile().expect("active").clone();
        let best = s.best_offer(&p).expect("an offer");
        assert_eq!(
            best.id, "NVIDIA A100-SXM4-80GB",
            "A40 is cheaper but not in the medium list"
        );
        assert!(fits(&p, best));
        assert!(
            !fits(&p, &offer("x", 48, Some(1.0))),
            "gpt-oss:120b (65 GB) cannot fit 48 GB"
        );
    }

    #[test]
    fn pulls_and_logs_fold_in() {
        let mut s = state();
        s.apply(Update::Pull {
            model: "m".into(),
            state: PullState::Running {
                status: "pulling".into(),
                completed: 1,
                total: 2,
            },
        });
        assert_eq!(s.pulls.len(), 1);
        s.apply(Update::Pull {
            model: "m".into(),
            state: PullState::Done,
        });
        assert!(s.pulls.is_empty());
        for i in 0..(LOG_CAP + 10) {
            s.apply(Update::Log(format!("{i}")));
        }
        assert_eq!(s.log.len(), LOG_CAP);
        s.apply(Update::Error("boom".into()));
        assert_eq!(s.error.as_deref(), Some("boom"));
        assert_eq!(s.log.back().map(String::as_str), Some("error: boom"));
    }

    #[test]
    fn money_and_hours_format() {
        assert_eq!(money(1.594), "$1.59");
        assert_eq!(hours(None), "unlimited");
        assert_eq!(hours(Some(5.62)), "5.6 h");
        assert_eq!(hours(Some(72.0)), "3.0 days");
    }

    pub(crate) fn test_app() -> (App, mpsc::Receiver<Cmd>, mpsc::Sender<Update>) {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (upd_tx, upd_rx) = mpsc::channel();
        let out = Outbox::new(upd_tx.clone(), egui::Context::default());
        let cancel = Arc::new(AtomicBool::new(false));
        (App::new(cmd_tx, upd_rx, out, cancel), cmd_rx, upd_tx)
    }
}

#[cfg(test)]
pub(crate) use tests::test_app;

/// Click-through tests: render the real UI in egui's test harness, feed it worker
/// updates, click, and check which commands reach the worker.
#[cfg(test)]
mod ui_tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::sync::mpsc::Receiver;

    fn pod(name: &str) -> Pod {
        serde_json::from_value(serde_json::json!({
            "id": "abc", "name": name, "desiredStatus": "RUNNING", "costPerHr": 1.59,
            "publicIp": "1.2.3.4", "portMappings": {"22": 2222}, "ports": ["22/tcp"], "gpuCount": 1
        }))
        .expect("pod json")
    }

    pub(super) fn harness(updates: Vec<Update>) -> (Harness<'static, App>, Receiver<Cmd>) {
        let (mut app, cmds, _tx) = test_app();
        app.st.apply(Update::Config(Box::default()));
        app.st.apply(Update::Account(Account {
            client_balance: 13.4,
            current_spend_per_hr: 0.8,
            spend_limit: None,
        }));
        app.st.apply(Update::Offers(
            1,
            vec![GpuOffer {
                id: "NVIDIA A100-SXM4-80GB".into(),
                display_name: "A100".into(),
                memory_gb: 80,
                gpu_count: 1,
                price_per_hr: Some(1.59),
                stock: Some("Low".into()),
                cuda: Vec::new(),
            }],
        ));
        for u in updates {
            app.st.apply(u);
        }
        let h = Harness::builder()
            .with_size(egui::vec2(1180.0, 900.0))
            .build_ui_state(|ui, app: &mut App| app.draw(ui), app);
        (h, cmds)
    }

    pub(super) fn sent(cmds: &Receiver<Cmd>) -> Vec<Cmd> {
        cmds.try_iter().collect()
    }

    #[test]
    fn launch_needs_confirmation_and_then_sends_launch() {
        let (mut h, cmds) = harness(vec![]);
        h.run();
        h.get_by_label_contains("Cheapest free match");
        h.get_by_label("Launch pod").click();
        h.run();
        assert!(
            !sent(&cmds).contains(&Cmd::Launch),
            "the first click only opens the dialog"
        );
        h.get_by_label("Launch pod?");
        h.get_by_label("Launch").click();
        h.run();
        assert!(sent(&cmds).contains(&Cmd::Launch));
    }

    #[test]
    fn low_runway_blocks_launch_until_overridden() {
        let (mut h, cmds) = harness(vec![Update::Account(Account {
            client_balance: 1.0,
            current_spend_per_hr: 0.8,
            spend_limit: None,
        })]);
        h.run();
        h.get_by_label("Launch pod").click();
        h.run();
        h.get_by_label_contains("Under an hour of runway");
        h.get_by_label("Launch").click();
        h.run();
        assert!(
            !sent(&cmds).contains(&Cmd::Launch),
            "disabled until the override is ticked"
        );
        h.get_by_label("Launch anyway").click();
        h.run();
        h.get_by_label("Launch").click();
        h.run();
        assert!(sent(&cmds).contains(&Cmd::Launch));
    }

    #[test]
    fn running_pod_shows_controls_and_tunnel_state() {
        let (mut h, cmds) = harness(vec![Update::Pods(vec![
            pod("offrig-medium"),
            pod("ai-playtest-personas"),
        ])]);
        h.run();
        h.get_by_label("offrig-medium (abc)");
        h.get_by_label_contains("closed: Zed's pod models are unreachable");
        h.get_by_label("Open tunnel").click();
        h.run();
        assert!(sent(&cmds).contains(&Cmd::OpenTunnel));
        h.state_mut().st.apply(Update::Tunnel(true));
        h.run();
        h.get_by_label_contains("open on 127.0.0.1:11435");
        h.get_by_label("Close tunnel").click();
        h.run();
        assert!(sent(&cmds).contains(&Cmd::CloseTunnel));
    }

    #[test]
    fn shutdown_asks_and_explains_data_loss() {
        let (mut h, cmds) = harness(vec![Update::Pods(vec![pod("offrig-medium")])]);
        h.run();
        h.get_by_label("Shut down").click();
        h.run();
        h.get_by_label("Shut down the pod?");
        h.get_by_label_contains("deletes the pod disk");
        h.get_by_label("Cancel").click();
        h.run();
        assert!(h.query_by_label("Shut down the pod?").is_none());
        assert!(sent(&cmds).is_empty(), "cancel sends nothing");
    }

    #[test]
    fn guard_results_render_pass_and_fail() {
        let (mut h, cmds) = harness(vec![
            Update::Pods(vec![pod("offrig-medium")]),
            Update::Guard(vec![
                Check {
                    name: "Tunnel avoids the local Ollama port",
                    ok: true,
                    detail: "11435".into(),
                },
                Check {
                    name: "Pod models are not on this machine",
                    ok: false,
                    detail: "also local: x".into(),
                },
            ]),
        ]);
        h.run();
        h.get_by_label("Tunnel avoids the local Ollama port");
        h.get_by_label("also local: x");
        h.get_by_label("Run checks").click();
        h.run();
        assert!(sent(&cmds).contains(&Cmd::Guard));
    }

    #[test]
    fn pull_field_sends_the_typed_model() {
        let (mut h, cmds) = harness(vec![Update::Pods(vec![pod("offrig-medium")])]);
        h.state_mut().ui.pull_input = "gpt-oss:120b".into();
        h.run();
        h.get_by_label("Pull").click();
        h.run();
        assert!(sent(&cmds).contains(&Cmd::Pull("gpt-oss:120b".into())));
    }

    #[test]
    fn cancel_launch_stops_a_gpu_wait() {
        let (mut h, _cmds) = harness(vec![Update::Busy(Some("Launching the pod".into()))]);
        // The busy spinner repaints forever, so step frames instead of run().
        h.run_steps(3);
        h.get_by_label("fail at once");
        assert!(!h.state().cancel.load(Ordering::SeqCst));
        h.get_by_label("Cancel launch").click();
        h.run_steps(3);
        assert!(
            h.state().cancel.load(Ordering::SeqCst),
            "the worker sees the flag"
        );
    }

    #[test]
    fn other_pods_are_listed_but_not_controlled() {
        let (mut h, _cmds) = harness(vec![Update::Pods(vec![pod("ai-playtest-personas")])]);
        h.run();
        h.get_by_label("No pod running");
        h.get_by_label_contains("ai-playtest-personas");
        assert!(h.query_by_label("Shut down").is_none());
    }

    #[test]
    fn unguarded_watchdog_shows_warning_and_blocks_launch() {
        let (mut h, _cmds) = harness(vec![Update::Watchdog(vec![UnguardedPlan {
            project: "demo".into(),
            lane: Some("demo".into()),
            plan_id: 7,
            profile: "small".into(),
            pod_id: Some("p1".into()),
            error: "cannot guard without RUNPOD_API_KEY".into(),
        }])]);
        h.run();
        h.get_by_label_contains("Watchdog not guarding: demo plan 7 (small)");
        h.get_by_label("Launch pod").click();
        h.run();
        assert!(
            h.query_by_label("Launch pod?").is_none(),
            "launch must be disabled when watchdog is not guarding"
        );
    }
}

#[cfg(test)]
mod more_ui_tests;
