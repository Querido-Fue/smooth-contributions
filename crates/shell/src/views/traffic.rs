//! Cumulative transfers for one opening of the network panel.
use crate::state::{Act, IconRef};
use crate::ui::*;
use smooth_core::i18n::tr;
use smooth_core::Rect;
use smooth_platform::traffic::{Program, Report};

const ROW: f32 = 40.;
const HEADER: f32 = 40.;
const VISIBLE: f32 = 6.;

fn content_height(report: &Report) -> f32 {
    match report {
        Report::Rows(rows, _) => rows.len().max(1) as f32 * ROW,
        Report::NeedPermission | Report::Failed(_) => 76.,
        Report::Loading => ROW,
    }
}

pub fn height(report: &Report) -> f32 {
    HEADER + content_height(report).min(VISIBLE * ROW)
}

// Keep the elapsed time in sight while scrolling.
pub fn header(ui: &mut Ui, mut area: Rect) {
    let report = &ui.st.programs;
    area.cut_top(8.);
    let mut h = area.cut_top(HEADER - 8.).inset(4., 0.);
    if let Report::Rows(_, seconds) = report {
        let elapsed = smooth_core::transfers::duration(*seconds);
        let width = ui.p.measure(&elapsed, 12.5, 500).ceil() + 6.;
        ui.right(&elapsed, h.cut_right(width), 12.5, 500, ui.c.dim);
    }
    ui.text(tr("Transfers by app"), h, 13., 600, ui.c.text);
    ui.out.body = Some((area, content_height(report)));
}

pub fn body(ui: &mut Ui) {
    let (st, c) = (ui.st, ui.c);
    let mut a = ui.p.area();
    match &st.programs {
        Report::Loading => ui.center(tr("Refreshing…"), a, 13., 400, c.dim),
        Report::NeedPermission => {
            ui.center(tr("Windows needs your permission"), a.cut_top(32.), 12.5, 400, c.dim);
            ui.button(a.cut_top(36.), Some(g::SHIELD), tr("Allow network measurement"), Kind::Normal, Act::ReadTraffic);
        }
        Report::Failed(code) => {
            ui.center(&format!("{} ({code})", tr("That did not work")), a.cut_top(32.), 12.5, 400, c.dim);
            ui.button(a.cut_top(36.), Some(g::REFRESH), tr("Try again"), Kind::Normal, Act::ReadTraffic);
        }
        Report::Rows(rows, _) if rows.is_empty() => ui.center(tr("Nothing to show yet"), a, 13., 400, c.dim),
        Report::Rows(rows, _) => {
            for (i, app) in rows.iter().enumerate() {
                let row = a.cut_top(ROW);
                if i % 2 == 0 {
                    ui.p.fill(row, 10., c.card);
                }
                program(ui, row, app);
            }
        }
    }
}

fn program(ui: &mut Ui, row: Rect, app: &Program) {
    let c = ui.c;
    let mut content = row.inset(9., 0.);
    let label = if app.path.is_empty() { format!("PID {}", app.pid) } else { ui.st.app_name(&app.path) };
    let spot = ui.spot(row, &label, 10., Act::None);
    spot.detail = format!("{} {}, {} {}", tr("Download"), bytes(app.down), tr("Upload"), bytes(app.up));
    spot.tip = Some(if app.path.is_empty() { label.clone() } else { app.path.clone() });
    for (arrow, n, color) in [(g::UP, app.up, c.good), (g::DOWN, app.down, c.accent)] {
        let mut value = content.cut_right(92.);
        ui.p.icon(arrow, value.cut_left(20.), 11., color);
        ui.right(&bytes(n), value, 12., 500, if app.active { c.text } else { c.dim });
        content.cut_right(6.);
    }
    let icon = content.cut_left(26.).center(20., 20.);
    if app.path.is_empty() {
        ui.p.icon(g::APPS, icon, 16., c.dim);
    } else {
        ui.picture(&IconRef::App(app.path.clone()), icon);
    }
    content.cut_left(6.);
    ui.text(&label, content, 12.5, 500, if app.active { c.text } else { c.dim });
}

#[test]
fn only_the_list_scrolls_after_six_rows() {
    for n in [0, 1, 5, 6, 7, 42] {
        let report = Report::Rows(vec![Program::default(); n], 63);
        assert_eq!(height(&report), HEADER + n.clamp(1, 6) as f32 * ROW);
        assert_eq!(content_height(&report), n.max(1) as f32 * ROW);
    }
}
