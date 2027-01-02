//! Charts, drawn here as SVG: stacked columns and lines over time, ranked
//! bars, sparklines, an outcome strip, an hour-by-weekday heatmap, meters,
//! and a segmented bar. Pure functions from numbers to markup.
//!
//! Every chart is a `<figure>` with a title, a legend when it has two or
//! more series, a `<title>` on each mark (the native tooltip), the `data-`
//! attributes `app.js` builds its own tooltip from, and a table with every
//! value beside it, so nothing is read only by hovering or only by color.
//! Colors are classes (`fill-s1`, `stroke-s2`, `fill-q4`): the stylesheet
//! sets them for light and dark, and the Content-Security-Policy allows no
//! inline style. Marks follow the dataviz rules in `crates/web/SOURCES.md`:
//! bars 24 px wide at most with 4 px rounded data ends, 2 px lines, a 2 px
//! surface gap between stacked segments, hairline grid lines, one axis.

use std::fmt::Write as _;

use crate::esc;
use crate::ui::count;

/// A categorical color: slots 1 to 8 in a fixed order, or the gray of
/// "Other". The order is part of the palette's check, so a slot follows
/// its entity (a partner keeps its color), never its rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slot {
    S(u8),
    Other,
}

impl Slot {
    /// Slot `i` from 0; past the eighth, "Other".
    pub(crate) fn nth(i: usize) -> Self {
        if i < 8 { Self::S(i as u8 + 1) } else { Self::Other }
    }

    fn class(self) -> String {
        match self {
            Self::S(n) => format!("s{n}"),
            Self::Other => "other".into(),
        }
    }
}

/// One series of a time chart: a value per bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Series {
    pub name: String,
    pub slot: Slot,
    pub values: Vec<i64>,
}

/// A chart over time: equal buckets from `start`, `step` seconds each.
#[derive(Debug, Clone)]
pub(crate) struct TimeChart<'a> {
    /// Unique on the page: the SVG's title and description are found by it.
    pub id: &'a str,
    pub title: &'a str,
    /// Beside the title: what a bucket is (`per day, UTC`).
    pub note: &'a str,
    pub start: i64,
    pub step: i64,
    pub series: Vec<Series>,
    /// What's counted, plural: `messages`.
    pub unit: &'a str,
    /// Said instead of a chart when every value is zero.
    pub empty: &'a str,
}

// Drawn small and scaled up by the browser: at a half-width card's ~420
// px, the 12-unit text is about 10 px.
const W: f64 = 480.0;
const H: f64 = 200.0;
const LEFT: f64 = 40.0;
const RIGHT: f64 = 12.0;
const TOP: f64 = 10.0;
const BOTTOM: f64 = 24.0;

/// At most this many buckets get a tab stop each; past it, the table is
/// the keyboard's way to the values.
const FOCUSABLE: usize = 31;

/// Clean tick values from 0 to at least `max`: steps of 1, 2, or 5 times
/// a power of ten, four or five of them.
pub(crate) fn ticks(max: i64) -> Vec<i64> {
    if max <= 0 {
        return vec![0, 1];
    }
    let rough = max as f64 / 4.0;
    let mag = 10f64.powf(rough.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|m| m * mag)
        .find(|s| *s >= rough)
        .unwrap_or(10.0 * mag)
        .max(1.0)
        .round() as i64;
    let top = (max + step - 1) / step * step;
    (0..=top / step).map(|i| i * step).collect()
}

/// A bucket's label on the axis, and its longer name in a tooltip.
fn bucket_names(t: i64, step: i64) -> (String, String) {
    let Ok(ts) = jiff::Timestamp::from_second(t) else { return (String::new(), String::new()) };
    if step < 86_400 {
        (ts.strftime("%H:%M").to_string(), ts.strftime("%b %d %H:%MZ").to_string())
    } else if step < 7 * 86_400 {
        (ts.strftime("%b %d").to_string(), ts.strftime("%a %b %d").to_string())
    } else {
        (ts.strftime("%b %d").to_string(), format!("Week of {}", ts.strftime("%b %d")))
    }
}

/// The SVG's opening, with its accessible name and description.
fn svg_open(id: &str, title: &str, desc: &str, w: f64, h: f64) -> String {
    format!(
        "<svg viewBox=\"0 0 {w} {h}\" role=\"img\" aria-labelledby=\"{id}-t {id}-d\">\
         <title id=\"{id}-t\">{}</title><desc id=\"{id}-d\">{}</desc>",
        esc(title),
        esc(desc)
    )
}

fn figure(id: &str, title: &str, note: &str, inner: &str) -> String {
    let note = if note.is_empty() {
        String::new()
    } else {
        format!("<span class=\"muted small\">{}</span>", esc(note))
    };
    format!(
        "<figure class=\"chart\" id=\"{id}\"><figcaption><h3>{}</h3>{note}</figcaption>{inner}</figure>",
        esc(title)
    )
}

fn legend(series: &[(&str, Slot)], line: bool) -> String {
    if series.len() < 2 {
        return String::new();
    }
    let mut out = String::from("<ul class=\"legend\">");
    for (name, slot) in series {
        let _ = write!(
            out,
            "<li><span class=\"key {}{}\"></span>{}</li>",
            if line { "line-key " } else { "" },
            slot.class(),
            esc(name)
        );
    }
    out.push_str("</ul>");
    out
}

/// The table every chart has beside it.
fn table_view(head: &[String], rows: &[Vec<String>]) -> String {
    let mut out = String::from(
        "<details class=\"table-view\"><summary>Table</summary><div class=\"table-wrap\"><table><thead><tr>",
    );
    for (i, h) in head.iter().enumerate() {
        let _ = write!(out, "<th{}>{}</th>", if i > 0 { " class=\"num\"" } else { "" }, esc(h));
    }
    out.push_str("</tr></thead><tbody>");
    for r in rows {
        out.push_str("<tr>");
        for (i, c) in r.iter().enumerate() {
            let _ = write!(out, "<td{}>{}</td>", if i > 0 { " class=\"num\"" } else { "" }, esc(c));
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div></details>");
    out
}

/// What a tooltip says of one bucket, for `app.js`: a heading, then rows of
/// name, value, and color slot, tab-separated, one per line. An attribute
/// value, escaped like any other.
fn tip(head: &str, rows: &[(&str, String, Slot)]) -> String {
    let rows: Vec<String> =
        rows.iter().map(|(n, v, s)| format!("{n}\t{v}\t{}", s.class())).collect();
    format!(" data-tip-head=\"{}\" data-tip-rows=\"{}\"", esc(head), esc(&rows.join("\n")))
}

/// The y axis's grid lines and labels, for `ticks`, over a plot `ph` high.
fn y_axis(out: &mut String, ticks: &[i64], ph: f64) {
    let top = *ticks.last().unwrap_or(&1) as f64;
    for t in ticks {
        let y = TOP + ph - (*t as f64 / top) * ph;
        let class = if *t == 0 { "axis-line" } else { "grid-line" };
        let _ = write!(
            out,
            "<line class=\"{class}\" x1=\"{LEFT}\" x2=\"{}\" y1=\"{y:.1}\" y2=\"{y:.1}\"/>\
             <text x=\"{}\" y=\"{:.1}\" text-anchor=\"end\">{}</text>",
            W - RIGHT,
            LEFT - 8.0,
            y + 3.5,
            count(*t)
        );
    }
}

/// Labels along the bottom: at most six, evenly spread.
fn x_axis(
    out: &mut String,
    n: usize,
    x_of: impl Fn(usize) -> f64,
    label: impl Fn(usize) -> String,
) {
    let stride = n.div_ceil(6).max(1);
    for i in (0..n).step_by(stride) {
        let _ = write!(
            out,
            "<text x=\"{:.1}\" y=\"{}\" text-anchor=\"middle\">{}</text>",
            x_of(i),
            H - 8.0,
            esc(&label(i))
        );
    }
}

/// A column's path: square at the baseline, its top corners rounded.
fn column_path(x: f64, y: f64, w: f64, h: f64, round: bool) -> String {
    let r = if round { 4f64.min(h).min(w / 2.0) } else { 0.0 };
    format!(
        "M{x:.1} {b:.1}V{t:.1}Q{x:.1} {y:.1} {xr:.1} {y:.1}H{xw:.1}Q{xe:.1} {y:.1} {xe:.1} {t:.1}V{b:.1}Z",
        b = y + h,
        t = y + r,
        xr = x + r,
        xw = x + w - r,
        xe = x + w,
    )
}

/// Said where a series of readings has none in a bucket.
const NO_SAMPLE: &str = "no sample";

/// Whether series `j` has a value in bucket `i`: always for counts; for
/// readings, where `seen` says one was taken.
fn has(seen: Option<&[Vec<bool>]>, j: usize, i: usize) -> bool {
    seen.is_none_or(|seen| seen.get(j).and_then(|s| s.get(i)).copied().unwrap_or(false))
}

/// The table of a chart over time. Counts get a total for each period
/// (where every series has one); readings (shares, levels) don't add up,
/// so they get none.
fn time_table(c: &TimeChart<'_>, seen: Option<&[Vec<bool>]>, counts: bool) -> String {
    let n = c.series.first().map_or(0, |s| s.values.len());
    let totals = counts && c.series.len() > 1;
    let mut head = vec!["Period".to_string()];
    head.extend(c.series.iter().map(|s| s.name.clone()));
    if totals {
        head.push("Total".into());
    }
    let rows: Vec<Vec<String>> = (0..n)
        .map(|i| {
            let mut r = vec![bucket_names(c.start + i as i64 * c.step, c.step).1];
            let mut total = 0;
            for (j, s) in c.series.iter().enumerate() {
                if !has(seen, j, i) {
                    r.push(NO_SAMPLE.into());
                    continue;
                }
                let v = s.values.get(i).copied().unwrap_or(0);
                total += v;
                r.push(count(v));
            }
            if totals {
                r.push(if (0..c.series.len()).all(|j| has(seen, j, i)) {
                    count(total)
                } else {
                    NO_SAMPLE.into()
                });
            }
            r
        })
        .collect();
    table_view(&head, &rows)
}

fn empty(c: &TimeChart<'_>) -> Option<String> {
    let none = c.series.iter().all(|s| s.values.iter().all(|v| *v == 0));
    none.then(|| {
        figure(c.id, c.title, c.note, &format!("<div class=\"chart-empty\">{}</div>", esc(c.empty)))
    })
}

/// Stacked columns, one per bucket: how much, and from where.
pub(crate) fn columns(c: &TimeChart<'_>) -> String {
    draw_columns(c, None)
}

/// Stacked columns of what was counted only at times (the warnings logged,
/// while the daemon ran): `seen[j][i]` says whether series `j` was counted
/// in bucket `i`. A bucket without has no column, and says "no sample" in
/// its tooltip and table, never a zero; a chart counted all zeros is drawn,
/// not said to have nothing, so a zero is told from a time not counted.
pub(crate) fn sampled_columns(c: &TimeChart<'_>, seen: &[Vec<bool>]) -> String {
    draw_columns(c, Some(seen))
}

fn draw_columns(c: &TimeChart<'_>, seen: Option<&[Vec<bool>]>) -> String {
    if seen.is_none_or(|rows| !rows.iter().flatten().any(|v| *v))
        && let Some(e) = empty(c)
    {
        return e;
    }
    let n = c.series.first().map_or(0, |s| s.values.len());
    let totals: Vec<i64> = (0..n)
        .map(|i| c.series.iter().map(|s| s.values.get(i).copied().unwrap_or(0)).sum())
        .collect();
    let max = totals.iter().copied().max().unwrap_or(0);
    let ticks = ticks(max);
    let top = *ticks.last().unwrap_or(&1) as f64;
    let (pw, ph) = (W - LEFT - RIGHT, H - TOP - BOTTOM);
    let band = pw / n.max(1) as f64;
    let bar = (band * 0.7).clamp(1.0, 24.0);
    let x_of = |i: usize| LEFT + band * (i as f64 + 0.5);
    let total: i64 = totals.iter().sum();
    let desc = format!("{} {} in all, at most {} in one period", count(total), c.unit, count(max));
    let mut out = svg_open(c.id, c.title, &desc, W, H);
    y_axis(&mut out, &ticks, ph);
    for (i, total) in totals.iter().enumerate() {
        let x = x_of(i) - bar / 2.0;
        let mut base = TOP + ph;
        let parts: Vec<(usize, i64)> = c
            .series
            .iter()
            .enumerate()
            .map(|(k, s)| (k, s.values.get(i).copied().unwrap_or(0)))
            .filter(|(_, v)| *v > 0)
            .collect();
        for (j, (k, v)) in parts.iter().enumerate() {
            let full = *v as f64 / top * ph;
            // The surface shows between stacked segments.
            let gap = if j > 0 && full > 2.5 { 2.0 } else { 0.0 };
            let h = (full - gap).max(0.5);
            let y = base - gap - h;
            let s = &c.series[*k];
            let _ = write!(
                out,
                "<path class=\"mark fill-{}\" d=\"{}\"><title>{}: {} {}</title></path>",
                s.slot.class(),
                column_path(x, y, bar, h, j + 1 == parts.len()),
                esc(&s.name),
                count(*v),
                esc(c.unit),
            );
            base -= full;
        }
        let (_, long) = bucket_names(c.start + i as i64 * c.step, c.step);
        let rows: Vec<(&str, String, Slot)> = c
            .series
            .iter()
            .enumerate()
            .map(|(j, s)| {
                let v = if has(seen, j, i) {
                    count(s.values.get(i).copied().unwrap_or(0))
                } else {
                    NO_SAMPLE.into()
                };
                (s.name.as_str(), v, s.slot)
            })
            .collect();
        let label = if (0..c.series.len()).all(|j| has(seen, j, i)) {
            format!("{} {}", count(*total), c.unit)
        } else {
            NO_SAMPLE.into()
        };
        let _ = write!(
            out,
            "<rect class=\"hit\" x=\"{:.1}\" y=\"{TOP}\" width=\"{band:.1}\" height=\"{ph}\"{}{}>\
             <title>{}: {}</title></rect>",
            LEFT + band * i as f64,
            tip(&long, &rows),
            if n <= FOCUSABLE { " tabindex=\"0\"" } else { "" },
            esc(&long),
            esc(&label),
        );
    }
    x_axis(&mut out, n, x_of, |i| bucket_names(c.start + i as i64 * c.step, c.step).0);
    out.push_str("</svg>");
    let names: Vec<(&str, Slot)> = c.series.iter().map(|s| (s.name.as_str(), s.slot)).collect();
    let inner = format!("{out}{}{}", legend(&names, false), time_table(c, seen, true));
    figure(c.id, c.title, c.note, &inner)
}

/// Lines over time, one per series; a single series gets a soft area and
/// its last value at the end.
pub(crate) fn lines(c: &TimeChart<'_>) -> String {
    draw_lines(c, None)
}

/// Readings over time (a share of the time up, how many nodes were known),
/// drawn as [`lines`] are, but only where they were taken: `seen[j][i]`
/// says whether series `j` has one in bucket `i`. A bucket without is a gap
/// in its line, and "no sample" in its tooltip and table, never a zero; a
/// reading of zero is drawn like any other. Readings don't add up, so the
/// table has no total.
pub(crate) fn readings(c: &TimeChart<'_>, seen: &[Vec<bool>]) -> String {
    draw_lines(c, Some(seen))
}

fn draw_lines(c: &TimeChart<'_>, seen: Option<&[Vec<bool>]>) -> String {
    let n = c.series.first().map_or(0, |s| s.values.len());
    let nothing = match seen {
        None => c.series.iter().all(|s| s.values.iter().all(|v| *v == 0)),
        Some(_) => !(0..c.series.len()).any(|j| (0..n).any(|i| has(seen, j, i))),
    };
    if nothing {
        return figure(
            c.id,
            c.title,
            c.note,
            &format!("<div class=\"chart-empty\">{}</div>", esc(c.empty)),
        );
    }
    let max = c
        .series
        .iter()
        .enumerate()
        .flat_map(|(j, s)| s.values.iter().enumerate().filter(move |(i, _)| has(seen, j, *i)))
        .map(|(_, v)| *v)
        .max()
        .unwrap_or(0);
    let ticks = ticks(max);
    let top = *ticks.last().unwrap_or(&1) as f64;
    let (pw, ph) = (W - LEFT - RIGHT - 28.0, H - TOP - BOTTOM);
    let x_of = |i: usize| {
        if n <= 1 { LEFT + pw / 2.0 } else { LEFT + pw * i as f64 / (n - 1) as f64 }
    };
    let y_of = |v: i64| TOP + ph - v as f64 / top * ph;
    let desc = format!("{} over {} periods, at most {}", c.unit, n, count(max));
    let mut out = svg_open(c.id, c.title, &desc, W, H);
    y_axis(&mut out, &ticks, ph);
    let single = c.series.len() == 1;
    for (j, s) in c.series.iter().enumerate() {
        // Each run of buckets with a value: one stretch of line (of counts,
        // the whole series is one run).
        let mut runs: Vec<Vec<(f64, f64)>> = Vec::new();
        let mut last = None;
        for (i, v) in s.values.iter().enumerate() {
            if !has(seen, j, i) {
                continue;
            }
            match runs.last_mut() {
                Some(run) if i > 0 && has(seen, j, i - 1) => run.push((x_of(i), y_of(*v))),
                _ => runs.push(vec![(x_of(i), y_of(*v))]),
            }
            last = Some(*v);
        }
        let (Some(end), Some(last)) = (runs.last().and_then(|r| r.last()).copied(), last) else {
            continue;
        };
        let mut d = String::new();
        for run in &runs {
            for (k, (x, y)) in run.iter().enumerate() {
                let _ = write!(d, "{}{x:.1} {y:.1}", if k == 0 { "M" } else { "L" });
            }
        }
        if single {
            for run in runs.iter().filter(|r| r.len() > 1) {
                let mut area = String::new();
                for (k, (x, y)) in run.iter().enumerate() {
                    let _ = write!(area, "{}{x:.1} {y:.1}", if k == 0 { "M" } else { "L" });
                }
                let _ = write!(
                    out,
                    "<path class=\"area fill-{}\" d=\"{area}L{:.1} {b:.1}L{:.1} {b:.1}Z\"/>",
                    s.slot.class(),
                    run[run.len() - 1].0,
                    run[0].0,
                    b = TOP + ph
                );
            }
        }
        let _ = write!(out, "<path class=\"line stroke-{}\" d=\"{d}\"/>", s.slot.class());
        // A reading alone between gaps has no line to be seen on: a dot
        // (the last has its own, below).
        for run in runs[..runs.len() - 1].iter().filter(|r| r.len() == 1) {
            let _ = write!(
                out,
                "<circle class=\"dot fill-{}\" cx=\"{:.1}\" cy=\"{:.1}\" r=\"3\"/>",
                s.slot.class(),
                run[0].0,
                run[0].1
            );
        }
        let (x, y) = end;
        let _ = write!(
            out,
            "<circle class=\"dot fill-{}\" cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"4\"><title>{}: {}</title></circle>",
            s.slot.class(),
            esc(&s.name),
            count(last)
        );
        if single {
            let _ = write!(
                out,
                "<text class=\"value\" x=\"{:.1}\" y=\"{:.1}\">{}</text>",
                x + 8.0,
                y + 4.0,
                count(last)
            );
        }
    }
    let band = if n > 1 { pw / (n - 1) as f64 } else { pw };
    for i in 0..n {
        let (_, long) = bucket_names(c.start + i as i64 * c.step, c.step);
        let rows: Vec<(&str, String, Slot)> = c
            .series
            .iter()
            .enumerate()
            .map(|(j, s)| {
                let v = if has(seen, j, i) {
                    count(s.values.get(i).copied().unwrap_or(0))
                } else {
                    NO_SAMPLE.into()
                };
                (s.name.as_str(), v, s.slot)
            })
            .collect();
        let summary: Vec<String> = rows.iter().map(|(name, v, _)| format!("{name} {v}")).collect();
        // Within the chart: with few points, the band around either end
        // would reach past it, over the chart beside (the SVG's overflow
        // is visible), and take its pointer.
        let x = x_of(i);
        let left = (x - band / 2.0).max(0.0);
        let width = (x + band / 2.0).min(W) - left;
        let _ = write!(
            out,
            "<rect class=\"hit\" data-x=\"{x:.1}\" x=\"{left:.1}\" y=\"{TOP}\" width=\"{width:.1}\" height=\"{ph}\"{}{}>\
             <title>{}: {}</title></rect>",
            tip(&long, &rows),
            if n <= FOCUSABLE { " tabindex=\"0\"" } else { "" },
            esc(&long),
            esc(&summary.join(", ")),
        );
    }
    x_axis(&mut out, n, x_of, |i| bucket_names(c.start + i as i64 * c.step, c.step).0);
    out.push_str("</svg>");
    let names: Vec<(&str, Slot)> = c.series.iter().map(|s| (s.name.as_str(), s.slot)).collect();
    let inner = format!("{out}{}{}", legend(&names, true), time_table(c, seen, false));
    figure(c.id, c.title, c.note, &inner)
}

/// Ranked horizontal bars, largest first, in one color: the parts of a
/// whole, compared.
pub(crate) fn bars(
    id: &str,
    title: &str,
    note: &str,
    unit: &str,
    rows: &[(String, i64)],
) -> String {
    let mut rows: Vec<&(String, i64)> = rows.iter().filter(|(_, v)| *v > 0).collect();
    if rows.is_empty() {
        return figure(
            id,
            title,
            note,
            &format!("<div class=\"chart-empty\">No {}.</div>", esc(unit)),
        );
    }
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let max = rows[0].1 as f64;
    let (label_w, value_w, row_h) = (96.0, 44.0, 26.0);
    let h = row_h * rows.len() as f64 + 4.0;
    let span = W - label_w - value_w;
    let total: i64 = rows.iter().map(|r| r.1).sum();
    let desc = format!("{} {} in all, most for {}", count(total), unit, rows[0].0);
    let mut out = svg_open(id, title, &desc, W, h);
    for (i, (name, v)) in rows.iter().enumerate() {
        let y = 2.0 + row_h * i as f64;
        let len = (*v as f64 / max * span).max(1.0);
        let bar = 16.0;
        let by = y + (row_h - bar) / 2.0;
        // Rounded at its end, square at the baseline.
        let r = 4f64.min(len / 2.0);
        let _ = write!(
            out,
            "<text class=\"label\" x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"end\">{}</text>\
             <path class=\"mark fill-s1\" d=\"M{label_w} {by:.1}H{:.1}Q{:.1} {by:.1} {:.1} {:.1}V{:.1}Q{:.1} {:.1} {:.1} {:.1}H{label_w}Z\">\
             <title>{}: {} {}</title></path>\
             <text class=\"value\" x=\"{:.1}\" y=\"{:.1}\">{}</text>",
            label_w - 8.0,
            y + row_h / 2.0 + 4.0,
            esc(name),
            label_w + len - r,
            label_w + len,
            label_w + len,
            by + r,
            by + bar - r,
            label_w + len,
            by + bar,
            label_w + len - r,
            by + bar,
            esc(name),
            count(*v),
            esc(unit),
            label_w + len + 6.0,
            y + row_h / 2.0 + 4.0,
            count(*v),
        );
    }
    out.push_str("</svg>");
    let table: Vec<Vec<String>> = rows.iter().map(|(n, v)| vec![n.clone(), count(*v)]).collect();
    let inner = format!("{out}{}", table_view(&[String::new(), capitalized(unit)], &table));
    figure(id, title, note, &inner)
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// A sparkline: a series' shape at a glance, in gray with its last point
/// marked. `label` says what it is, for its title.
pub(crate) fn sparkline(values: &[i64], label: &str) -> String {
    if values.is_empty() {
        return String::new();
    }
    let (w, h) = (96.0, 24.0);
    let max = values.iter().copied().max().unwrap_or(0).max(1) as f64;
    let n = values.len();
    let x_of =
        |i: usize| if n <= 1 { w / 2.0 } else { 2.0 + (w - 4.0) * i as f64 / (n - 1) as f64 };
    let y_of = |v: i64| h - 3.0 - v as f64 / max * (h - 6.0);
    let mut d = String::new();
    for (i, v) in values.iter().enumerate() {
        let _ = write!(d, "{}{:.1} {:.1}", if i == 0 { "M" } else { "L" }, x_of(i), y_of(*v));
    }
    let last = values[n - 1];
    let total: i64 = values.iter().sum();
    format!(
        "<svg class=\"spark\" viewBox=\"0 0 {w} {h}\" width=\"{w}\" height=\"{h}\" role=\"img\" aria-label=\"{}\">\
         <title>{}</title><path class=\"line stroke-other\" d=\"{d}\"/>\
         <circle class=\"fill-s1\" cx=\"{:.1}\" cy=\"{:.1}\" r=\"2.5\"/></svg>",
        esc(&format!("{label}: {} in all, {} in the last", count(total), count(last))),
        esc(&format!("{label}: {} in all, {} in the last", count(total), count(last))),
        x_of(n - 1),
        y_of(last),
    )
}

/// How a session went, for the outcome strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    Ok,
    Failed,
    Interrupted,
    Running,
}

/// The latest sessions in a row, oldest first: a dot for one that ended
/// well, a cross for one that failed, a ring for one cut off, a filled
/// accent dot for one under way. Shape and title carry the meaning, not
/// only the color.
pub(crate) fn strip(marks: &[(Mark, String)]) -> String {
    if marks.is_empty() {
        return String::new();
    }
    let step = 12.0;
    let w = step * marks.len() as f64;
    let mut out = format!(
        "<svg class=\"strip\" viewBox=\"0 0 {w} 14\" width=\"{w}\" height=\"14\" role=\"img\" aria-label=\"{}\">",
        esc(&strip_summary(marks))
    );
    for (i, (m, title)) in marks.iter().enumerate() {
        let cx = step * i as f64 + step / 2.0;
        let t = esc(title);
        let _ = match m {
            Mark::Ok => write!(
                out,
                "<circle class=\"fill-good\" cx=\"{cx}\" cy=\"7\" r=\"4\"><title>{t}</title></circle>"
            ),
            Mark::Running => write!(
                out,
                "<circle class=\"fill-s1\" cx=\"{cx}\" cy=\"7\" r=\"4\"><title>{t}</title></circle>"
            ),
            Mark::Interrupted => write!(
                out,
                "<circle class=\"axis-line\" fill=\"none\" stroke-width=\"2\" cx=\"{cx}\" cy=\"7\" r=\"3.5\"><title>{t}</title></circle>"
            ),
            Mark::Failed => write!(
                out,
                "<path class=\"fill-critical\" d=\"M{a} 3.5l2 2 2-2 1.5 1.5-2 2 2 2-1.5 1.5-2-2-2 2-1.5-1.5 2-2-2-2z\"><title>{t}</title></path>",
                a = cx - 2.0
            ),
        };
    }
    out.push_str("</svg>");
    out
}

fn strip_summary(marks: &[(Mark, String)]) -> String {
    let n = |m: Mark| marks.iter().filter(|(x, _)| *x == m).count();
    format!(
        "The last {} sessions: {} ok, {} failed, {} interrupted",
        marks.len(),
        n(Mark::Ok),
        n(Mark::Failed),
        n(Mark::Interrupted)
    )
}

/// Seven rows (Monday first) of 24 hours: how many in each hour of the
/// week, darker for more, in seven steps of one blue.
pub(crate) fn heatmap(
    id: &str,
    title: &str,
    note: &str,
    unit: &str,
    grid: &[[i64; 24]; 7],
) -> String {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let max = grid.iter().flatten().copied().max().unwrap_or(0);
    if max == 0 {
        return figure(
            id,
            title,
            note,
            &format!("<div class=\"chart-empty\">No {}.</div>", esc(unit)),
        );
    }
    let (left, top, cw, ch, gap) = (34.0, 18.0, 18.5, 18.0, 2.0);
    let w = left + 24.0 * cw;
    let h = top + 7.0 * ch;
    let total: i64 = grid.iter().flatten().sum();
    let desc =
        format!("{} {unit} by hour of the week, at most {} in one hour", count(total), count(max));
    let mut out = svg_open(id, title, &desc, w, h);
    for hour in (0..24).step_by(3) {
        let _ = write!(
            out,
            "<text x=\"{:.1}\" y=\"12\" text-anchor=\"middle\">{hour:02}</text>",
            left + cw * hour as f64 + cw / 2.0
        );
    }
    for (d, row) in grid.iter().enumerate() {
        let y = top + ch * d as f64;
        let _ = write!(
            out,
            "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"end\">{}</text>",
            left - 6.0,
            y + ch / 2.0 + 4.0,
            DAYS[d]
        );
        for (hour, v) in row.iter().enumerate() {
            let _ = write!(
                out,
                "<rect class=\"mark fill-q{}\" x=\"{:.1}\" y=\"{y:.1}\" width=\"{:.1}\" height=\"{:.1}\" rx=\"3\">\
                 <title>{} {hour:02}:00 UTC: {} {}</title></rect>",
                step_of(*v, max),
                left + cw * hour as f64,
                cw - gap,
                ch - gap,
                DAYS[d],
                count(*v),
                esc(unit),
            );
        }
    }
    out.push_str("</svg>");
    let mut scale = String::from("<ul class=\"legend\"><li>Fewer</li>");
    for q in 1..=7 {
        let _ = write!(
            scale,
            "<li><svg width=\"14\" height=\"14\" aria-hidden=\"true\"><rect class=\"fill-q{q}\" width=\"14\" height=\"14\" rx=\"3\"/></svg></li>"
        );
    }
    scale.push_str("<li>More</li></ul>");
    let mut head = vec!["Day".to_string()];
    head.extend((0..24).map(|h| format!("{h:02}")));
    let rows: Vec<Vec<String>> = grid
        .iter()
        .enumerate()
        .map(|(d, row)| {
            std::iter::once(DAYS[d].to_string()).chain(row.iter().map(|v| count(*v))).collect()
        })
        .collect();
    figure(id, title, note, &format!("{out}{scale}{}", table_view(&head, &rows)))
}

/// A value's step on the seven-step ramp: 0 for none, else 1 to 7, the
/// largest value always 7.
fn step_of(v: i64, max: i64) -> u8 {
    if v <= 0 || max <= 0 {
        return 0;
    }
    ((v * 7 + max - 1) / max).clamp(1, 7) as u8
}

/// A meter: how much of a limit is used, as a name, a bar, and a figure;
/// its fill warns past three quarters and is serious when full.
pub(crate) fn meter(name: &str, used: u64, limit: u64, figure: &str) -> String {
    let frac = if limit == 0 { 0.0 } else { (used as f64 / limit as f64).min(1.0) };
    let class = if frac >= 1.0 {
        "fill-serious"
    } else if frac >= 0.75 {
        "fill-warning"
    } else {
        "fill-q4"
    };
    let width = (frac * 100.0).max(if used > 0 { 2.0 } else { 0.0 });
    format!(
        "<span class=\"name\">{}</span><span class=\"bar\"><svg viewBox=\"0 0 100 8\" preserveAspectRatio=\"none\" \
         role=\"img\" aria-label=\"{}\"><rect class=\"track\" width=\"100\" height=\"8\" rx=\"4\"/>\
         <rect class=\"{class}\" width=\"{width:.1}\" height=\"8\" rx=\"4\"/></svg></span>\
         <span class=\"figure\">{}</span>",
        esc(name),
        esc(&format!("{name}: {figure}")),
        esc(figure)
    )
}

/// One whole split into its parts, as a thin bar with a legend that gives
/// each part's name and amount.
pub(crate) fn segmented(label: &str, parts: &[(String, i64, Slot)]) -> String {
    let total: i64 = parts.iter().map(|p| p.1.max(0)).sum();
    if total == 0 {
        return String::new();
    }
    let mut x = 0.0;
    let mut bar = format!(
        "<svg class=\"segmented\" viewBox=\"0 0 100 8\" preserveAspectRatio=\"none\" role=\"img\" aria-label=\"{}\">",
        esc(label)
    );
    let shown: Vec<&(String, i64, Slot)> = parts.iter().filter(|p| p.1 > 0).collect();
    for (i, (name, v, slot)) in shown.iter().enumerate() {
        let w = *v as f64 / total as f64 * 100.0;
        // A hairline of surface between parts.
        let gap = if i + 1 < shown.len() { 0.6 } else { 0.0 };
        let _ = write!(
            bar,
            "<rect class=\"fill-{}\" x=\"{x:.2}\" width=\"{:.2}\" height=\"8\"><title>{}: {}</title></rect>",
            slot.class(),
            (w - gap).max(0.3),
            esc(name),
            count(*v)
        );
        x += w;
    }
    bar.push_str("</svg>");
    let mut legend = String::from("<ul class=\"legend\">");
    for (name, v, slot) in &shown {
        let _ = write!(
            legend,
            "<li><span class=\"key {}\"></span>{} <strong>{}</strong></li>",
            slot.class(),
            esc(name),
            count(*v)
        );
    }
    legend.push_str("</ul>");
    format!("<div class=\"seg\">{bar}{legend}</div>")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chart(series: Vec<Series>) -> TimeChart<'static> {
        TimeChart {
            id: "flow",
            title: "Received",
            note: "per day, UTC",
            start: 1_798_502_400,
            step: 86_400,
            series,
            unit: "messages",
            empty: "Nothing yet.",
        }
    }

    fn series(name: &str, slot: usize, values: &[i64]) -> Series {
        Series { name: name.into(), slot: Slot::nth(slot), values: values.to_vec() }
    }

    /// With two points, each hover band is within the chart, around its
    /// point, not over the chart beside it.
    #[test]
    fn line_hit_boxes_stay_inside_their_chart() {
        let c = chart(vec![series("Q3DEF", 0, &[4, 5])]);
        let svg = readings(&c, &[vec![true, true]]);
        let mut count = 0;
        for hit in svg.split("<rect class=\"hit\"").skip(1) {
            let attr = |name: &str| -> f64 {
                hit.split_once(&format!(" {name}=\""))
                    .unwrap()
                    .1
                    .split('"')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap()
            };
            let (left, width, point) = (attr("x"), attr("width"), attr("data-x"));
            assert!(left >= 0.0 && left + width <= W, "{left} + {width} exceeds the viewBox");
            assert!(left <= point && point <= left + width && width > 0.0);
            count += 1;
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn ticks_are_clean_and_cover_the_top() {
        assert_eq!(ticks(0), [0, 1]);
        assert_eq!(ticks(1), [0, 1]);
        assert_eq!(ticks(7), [0, 2, 4, 6, 8]);
        assert_eq!(ticks(10), [0, 5, 10]);
        assert_eq!(ticks(95), [0, 50, 100]);
        assert_eq!(ticks(1234), [0, 500, 1000, 1500]);
        for max in 1..500 {
            let t = ticks(max);
            assert!(*t.last().unwrap() >= max && t.len() <= 6, "{max}: {t:?}");
        }
    }

    #[test]
    fn columns_stack_with_a_legend_and_every_value_in_the_table() {
        let c = chart(vec![
            series("From partners", 0, &[3, 0, 12]),
            series("Local <users>", 1, &[1, 2, 0]),
        ]);
        let svg = columns(&c);
        assert!(
            svg.contains("<ul class=\"legend\">") && svg.contains("Local &lt;users&gt;"),
            "{svg}"
        );
        assert!(!svg.contains("<users>"), "names are escaped");
        // A segment per value above zero, in its series' color.
        assert_eq!(svg.matches("class=\"mark fill-s1\"").count(), 2);
        assert_eq!(svg.matches("class=\"mark fill-s2\"").count(), 2);
        // The table: every value, and each period's total.
        let table = &svg[svg.find("<details").unwrap()..];
        for v in
            ["<td class=\"num\">3</td>", "<td class=\"num\">12</td>", "<td class=\"num\">4</td>"]
        {
            assert!(table.contains(v), "{v}: {table}");
        }
        assert!(table.contains("Tue Dec 29") && table.contains("Thu Dec 31"), "{table}");
        assert!(
            svg.contains("data-tip-rows=\"From partners\t3\ts1\nLocal &lt;users&gt;\t1\ts2\""),
            "{svg}"
        );
        assert!(!svg.contains("style="), "no inline style");
    }

    #[test]
    fn one_series_needs_no_legend() {
        let svg = columns(&chart(vec![series("Received", 0, &[1, 2])]));
        assert!(!svg.contains("class=\"legend\""), "{svg}");
        let svg = lines(&chart(vec![series("Queued", 0, &[1, 5, 2])]));
        assert!(
            !svg.contains("class=\"legend\"") && svg.contains("class=\"area fill-s1\""),
            "{svg}"
        );
        assert!(svg.contains("<text class=\"value\""), "the last value at the end: {svg}");
    }

    #[test]
    fn nothing_to_show_says_so() {
        let svg = columns(&chart(vec![series("Received", 0, &[0, 0, 0])]));
        assert!(
            svg.contains("chart-empty") && svg.contains("Nothing yet.") && !svg.contains("<svg")
        );
        assert!(lines(&chart(vec![series("x", 0, &[])])).contains("chart-empty"));
    }

    #[test]
    fn a_single_bucket_still_draws() {
        let svg = lines(&chart(vec![series("Queued", 0, &[4])]));
        assert!(svg.contains("<circle class=\"dot fill-s1\""), "{svg}");
        let svg = columns(&chart(vec![series("Received", 0, &[4])]));
        assert!(svg.contains("class=\"mark fill-s1\""), "{svg}");
    }

    /// Readings: a bucket with none is a gap, a zero is a zero, and the
    /// table doesn't add shares up.
    #[test]
    fn readings_leave_gaps_and_keep_zeros() {
        let c = chart(vec![series("AXIP-1", 0, &[100, 0, 0, 50, 0]), series("AXIP-2", 1, &[0; 5])]);
        let seen = [vec![true, false, true, true, false], vec![true; 5]];
        let svg = readings(&c, &seen);
        // AXIP-1's line starts again after its gap, and ends where it was
        // last read; AXIP-2, down all the time, is drawn at zero.
        let line = |slot: &str| {
            let at = format!("<path class=\"line stroke-{slot}\" d=\"");
            let d = &svg[svg.find(&at).unwrap() + at.len()..];
            d[..d.find('"').unwrap()].to_string()
        };
        assert_eq!(line("s1").matches('M').count(), 2, "{svg}");
        assert_eq!(line("s1").matches('L').count(), 1, "{svg}");
        assert_eq!(line("s2").matches('L').count(), 4, "{svg}");
        assert!(svg.contains("<title>AXIP-1: 50</title>"), "the last reading: {svg}");
        assert!(svg.contains("data-tip-rows=\"AXIP-1\tno sample\ts1\nAXIP-2\t0\ts2\""), "{svg}");
        let table = &svg[svg.find("<details").unwrap()..];
        assert!(table.contains("<td class=\"num\">no sample</td>"), "{table}");
        assert!(table.contains("<td class=\"num\">0</td>"), "{table}");
        assert!(!table.contains("Total"), "{table}");
        // Every reading zero is still something to show; none at all isn't.
        let zeros = chart(vec![series("AXIP-1", 0, &[0, 0])]);
        assert!(!readings(&zeros, &[vec![true, true]]).contains("chart-empty"));
        assert!(readings(&zeros, &[vec![false, false]]).contains("chart-empty"));
        assert!(lines(&zeros).contains("chart-empty"), "counts of zero are nothing");
    }

    /// One series of readings: its area stops at the gaps too, and a
    /// reading alone between them is a dot.
    #[test]
    fn a_reading_between_gaps_is_a_dot() {
        let c = chart(vec![series("Nodes known", 0, &[4, 0, 6, 0, 7, 8])]);
        let svg = readings(&c, &[vec![true, false, true, false, true, true]]);
        assert_eq!(svg.matches("class=\"area fill-s1\"").count(), 1, "the one run of two: {svg}");
        assert_eq!(svg.matches("r=\"3\"/>").count(), 2, "4 and 6, alone: {svg}");
        assert!(svg.contains("<text class=\"value\""), "{svg}");
        assert!(svg.contains(">8</text>"), "{svg}");
    }

    #[test]
    fn slots_past_eight_are_other() {
        assert_eq!(Slot::nth(0), Slot::S(1));
        assert_eq!(Slot::nth(7), Slot::S(8));
        assert_eq!(Slot::nth(8), Slot::Other);
        assert_eq!(Slot::Other.class(), "other");
    }

    #[test]
    fn bars_rank_largest_first_and_leave_out_zero() {
        let svg = bars(
            "areas",
            "Busiest areas",
            "",
            "messages",
            &[("tech".into(), 3), ("ww".into(), 40), ("none".into(), 0)],
        );
        assert!(svg.find(">ww<").unwrap() < svg.find(">tech<").unwrap(), "{svg}");
        assert!(!svg.contains(">none<"), "{svg}");
        assert!(svg.contains("<td>ww</td><td class=\"num\">40</td>"), "{svg}");
        assert!(bars("x", "x", "", "messages", &[]).contains("chart-empty"));
    }

    #[test]
    fn the_heatmap_steps_from_none_to_most() {
        assert_eq!(step_of(0, 10), 0);
        assert_eq!(step_of(1, 10), 1);
        assert_eq!(step_of(10, 10), 7);
        assert_eq!(step_of(5, 10), 4);
        assert_eq!(step_of(6, 6), 7, "the largest is the darkest");
        let mut grid = [[0i64; 24]; 7];
        grid[0][14] = 6;
        grid[6][2] = 1;
        let svg = heatmap("hours", "When", "", "sessions", &grid);
        assert!(
            svg.contains("Mon 14:00 UTC: 6 sessions") && svg.contains("Sun 02:00 UTC: 1 sessions")
        );
        assert_eq!(svg.matches("class=\"mark fill-q7\"").count(), 1);
        assert!(heatmap("h", "When", "", "sessions", &[[0; 24]; 7]).contains("chart-empty"));
    }

    #[test]
    fn strips_meters_and_segments() {
        let s = strip(&[
            (Mark::Ok, "ok".into()),
            (Mark::Failed, "failed".into()),
            (Mark::Interrupted, "cut".into()),
        ]);
        assert!(s.contains("1 ok, 1 failed, 1 interrupted"), "{s}");
        assert!(s.contains("fill-good") && s.contains("fill-critical"), "{s}");
        assert_eq!(strip(&[]), "");
        assert!(meter("Store", 3, 4, "3 of 4").contains("fill-warning"));
        assert!(meter("Store", 4, 4, "4 of 4").contains("fill-serious"));
        assert!(meter("Store", 1, 4, "1 of 4").contains("fill-q4"));
        assert!(meter("Store", 0, 0, "none").contains("width=\"0.0\""));
        let seg =
            segmented("Held", &[("loop".into(), 3, Slot::nth(0)), ("age".into(), 0, Slot::nth(1))]);
        assert!(seg.contains("loop <strong>3</strong>") && !seg.contains("age"), "{seg}");
        assert_eq!(segmented("Held", &[]), "");
    }

    #[test]
    fn sparklines_end_on_their_last_value() {
        let s = sparkline(&[0, 3, 1], "Q2XYZ");
        assert!(s.contains("Q2XYZ: 4 in all, 1 in the last"), "{s}");
        assert_eq!(sparkline(&[], "x"), "");
    }
}
