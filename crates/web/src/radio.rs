//! The node, for the sysop: each AXIP port's link, its neighbor, and the
//! frames through it; over time, from the samples the daemon takes every
//! few minutes, the traffic on each port, how much of the time each link
//! was up, and how many NET/ROM nodes were known; the radio's room for
//! output; the node table; and who's been heard.

use std::fmt::Write as _;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use ferrite_store::Sample;
use serde::Deserialize;

use crate::charts::{self, Series, Slot, TimeChart};
use crate::traffic::Range;
use crate::ui::{self, Nav, Page};
use crate::{Web, esc};

/// The ranges the samples cover (they're kept 35 days).
const RANGES: [Range; 3] = [Range::Day, Range::Week, Range::Month];

#[derive(Deserialize, Default)]
pub(crate) struct NodeQuery {
    #[serde(default)]
    range: Option<String>,
}

/// Bucket `t` falls in, of `n` from `start`, if any.
fn index(t: i64, start: i64, step: i64, n: usize) -> Option<usize> {
    let i = (t - start).div_euclid(step);
    (0..n as i64).contains(&i).then_some(i as usize)
}

/// The samples of `prefix` and `port`'s metric (`rx:` and `AXIP-1`).
fn of<'a>(all: &'a [Sample], prefix: &str, port: &str) -> Vec<&'a Sample> {
    all.iter().filter(|s| s.metric.strip_prefix(prefix) == Some(port)).collect()
}

/// What a counter counted in each bucket: each rise since the sample
/// before it, in the later one's bucket; a fall is a restart, which
/// counted from zero.
pub(crate) fn counted(samples: &[&Sample], start: i64, step: i64, n: usize) -> Vec<i64> {
    let mut out = vec![0; n];
    for pair in samples.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let rise = if b.value >= a.value { b.value - a.value } else { b.value };
        if let Some(i) = index(b.at, start, step, n) {
            out[i] += rise;
        }
    }
    out
}

/// The average of the samples in each bucket, as a whole number, scaled by
/// `scale` (100 for a share of the time up); none in a bucket with none, a
/// time nobody looked, which isn't a zero (a link down all the time).
pub(crate) fn averaged(
    samples: &[&Sample],
    start: i64,
    step: i64,
    n: usize,
    scale: i64,
) -> Vec<Option<i64>> {
    let (mut sum, mut count) = (vec![0i64; n], vec![0i64; n]);
    for s in samples {
        if let Some(i) = index(s.at, start, step, n) {
            sum[i] += s.value * scale;
            count[i] += 1;
        }
    }
    sum.iter().zip(&count).map(|(s, c)| (*c > 0).then(|| (s + c / 2) / c)).collect()
}

pub(crate) async fn node(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(q): Query<NodeQuery>,
) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    // The week unless asked; a range the samples don't cover, the week.
    let range = match q.range.as_deref().map(|r| Range::parse(Some(r))) {
        Some(r) if RANGES.contains(&r) => r,
        _ => Range::Week,
    };
    let (b, n) = range.buckets();
    let now = jiff::Timestamp::now().as_second();
    let start = range.start(now);
    // A counter's rise into the first bucket needs the sample before it.
    let since = start - b.step;
    let got = web
        .read_store(move |s| {
            Ok((
                s.samples("rx:", since)?,
                s.samples("tx:", since)?,
                s.samples("up:", since)?,
                s.samples("nodes", since)?,
            ))
        })
        .await;
    let (rx, tx, up, nodes_known) = match got {
        Ok(g) => g,
        Err(r) => return r,
    };
    let snap = web.insights.as_ref().map(|i| i.snapshot()).unwrap_or_default();
    let nodes = web.mailbox.nodes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let heard = web.mailbox.heard.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let ports: Vec<String> = snap.links.iter().map(|l| l.port.clone()).collect();
    // The ports, now.
    let mut body = ui::updated(now, Some("the ports only: reload the page for the rest"));
    if snap.links.is_empty() {
        body.push_str("<div class=\"card\" id=\"ports\" data-live=\"30\"><p class=\"empty\">No AXIP ports: the node isn't running.</p></div>");
    } else {
        body.push_str(
            "<div class=\"card flush\" id=\"ports\" data-live=\"30\"><div class=\"table-wrap\"><table><thead><tr>\
             <th>Port</th><th>Neighbor</th><th>Link</th><th>Heard</th><th>NODES</th><th class=\"num\">Frames in</th>\
             <th class=\"num\">Frames out</th><th class=\"num\">Bytes in</th><th class=\"num\">Bytes out</th>\
             <th class=\"num\">Waiting</th><th>Address</th></tr></thead><tbody>",
        );
        for l in &snap.links {
            let (kind, word) = if l.down {
                ("serious", "down".to_string())
            } else if l.state == "connected" {
                ("good", l.state.clone())
            } else {
                ("idle", l.state.clone())
            };
            let when =
                |t: Option<i64>| t.map(|t| ui::when(t, now)).unwrap_or_else(|| "never".into());
            let _ = write!(
                body,
                "<tr><td><strong>{}</strong></td><td>{}</td><td>{}</td><td class=\"nowrap\">{}</td><td class=\"nowrap\">{}</td>\
                 <td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td>\
                 <td class=\"num\">{}</td><td class=\"muted\">{}</td></tr>",
                esc(&l.port),
                esc(&l.neighbor),
                ui::status(kind, &word),
                when(l.last_heard),
                when(l.last_nodes),
                ui::count(l.frames_in as i64),
                ui::count(l.frames_out as i64),
                ui::count(l.bytes_in as i64),
                ui::count(l.bytes_out as i64),
                ui::count(l.backlog as i64),
                esc(l.address.as_deref().unwrap_or("")),
            );
        }
        body.push_str("</tbody></table></div></div>");
    }

    // Over time, from the samples.
    body.push_str("<div class=\"section\">");
    body.push_str(&crate::traffic::range_row("/sysop/node?", range, &RANGES));
    let traffic: Vec<Series> = ports
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let mut values = counted(&of(&rx, "rx:", p), start, b.step, n);
            for (v, o) in values.iter_mut().zip(counted(&of(&tx, "tx:", p), start, b.step, n)) {
                *v += o;
            }
            Series { name: p.clone(), slot: Slot::nth(i), values }
        })
        .collect();
    let uptime: Vec<(String, Vec<Option<i64>>)> = ports
        .iter()
        .map(|p| (p.clone(), averaged(&of(&up, "up:", p), start, b.step, n, 100)))
        .collect();
    let known = vec![(
        "Nodes known".to_string(),
        averaged(&nodes_known.iter().collect::<Vec<_>>(), start, b.step, n, 1),
    )];
    // From the first bucket sampled: before it there's nothing to say, not
    // nothing happening (a link "up 0%" when nobody was looking).
    let first = rx
        .iter()
        .chain(&tx)
        .chain(&up)
        .chain(&nodes_known)
        .filter(|s| s.at >= start)
        .map(|s| s.at)
        .min();
    let skip = first.map_or(n, |t| ((t - start) / b.step).clamp(0, n as i64) as usize);
    let trim = |series: Vec<Series>| -> Vec<Series> {
        series.into_iter().map(|s| Series { values: s.values[skip..].to_vec(), ..s }).collect()
    };
    // What was sampled, as series, and in which buckets each was, so a
    // bucket with no sample is a gap, never a zero.
    let readings = |named: Vec<(String, Vec<Option<i64>>)>| -> (Vec<Series>, Vec<Vec<bool>>) {
        named
            .into_iter()
            .enumerate()
            .map(|(i, (name, r))| {
                let r = &r[skip..];
                let values = r.iter().map(|v| v.unwrap_or(0)).collect();
                (
                    Series { name, slot: Slot::nth(i), values },
                    r.iter().map(Option::is_some).collect(),
                )
            })
            .unzip()
    };
    let (uptime, uptime_seen) = readings(uptime);
    let (known, known_seen) = readings(known);
    let note = crate::sampled::note(range.note());
    let chart = |id, title, series, unit, empty| TimeChart {
        id,
        title,
        note: &note,
        start: start + skip as i64 * b.step,
        step: b.step,
        series,
        unit,
        empty,
    };
    let _ = write!(
        body,
        "<div class=\"grid two\"><section class=\"card\">{}</section><section class=\"card\">{}</section>\
         <section class=\"card\">{}</section>{}</div></div>",
        charts::columns(&chart(
            "port-frames",
            "Frames through each port",
            trim(traffic),
            "frames",
            "No frames sampled in this time."
        )),
        charts::readings(
            &chart(
                "link-up",
                "Links up, % of the time",
                uptime,
                "% up",
                "No links sampled in this time."
            ),
            &uptime_seen
        ),
        charts::readings(
            &chart(
                "nodes-known",
                "NET/ROM nodes known",
                known,
                "nodes",
                "No nodes sampled in this time."
            ),
            &known_seen
        ),
        radio_card(&snap),
    );

    // The node table, and who's been heard.
    if !nodes.is_empty() {
        let _ = write!(
            body,
            "<section class=\"card flush section\"><header><h2>NET/ROM nodes</h2><span class=\"muted\">{} known</span></header>\
             <div class=\"table-wrap\"><table><thead><tr><th>Node</th><th>Alias</th><th>Best route</th><th class=\"num\">Quality</th>\
             <th class=\"num\">Routes</th></tr></thead><tbody>",
            nodes.len()
        );
        for node in &nodes {
            let (via, quality) =
                node.routes.first().map_or((String::new(), 0), |(v, q, _)| (v.clone(), *q));
            let _ = write!(
                body,
                "<tr><td><strong>{}</strong></td><td>{}</td><td>{}</td><td class=\"num\">{quality}</td><td class=\"num\">{}</td></tr>",
                esc(&node.call),
                esc(&node.alias),
                esc(&via),
                node.routes.len()
            );
        }
        body.push_str("</tbody></table></div></section>");
    }
    if !heard.is_empty() {
        body.push_str(
            "<section class=\"card flush section\"><header><h2>Heard</h2></header><div class=\"table-wrap\"><table>\
             <thead><tr><th>Station</th><th>Port</th><th>Last heard</th><th class=\"num\">Frames</th></tr></thead><tbody>",
        );
        for h in &heard {
            let _ = write!(
                body,
                "<tr><td><strong>{}</strong></td><td>{}</td><td class=\"nowrap\">{}</td><td class=\"num\">{}</td></tr>",
                esc(&h.call),
                esc(&h.port),
                ui::when(h.last, now),
                ui::count(h.frames as i64)
            );
        }
        body.push_str("</tbody></table></div></section>");
    }
    let plural =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let sub = format!(
        "{}, {} known.",
        plural(snap.links.len(), "port", "ports"),
        plural(nodes.len(), "NET/ROM node", "NET/ROM nodes")
    );
    ui::render(&web, Some(&me), &Page::new("Node", Nav::Node).sub(sub), &body).into_response()
}

/// The radio's room for what sessions write: live sessions within their
/// allowance, ended ones within the budget.
fn radio_card(snap: &crate::insights::Snapshot) -> String {
    let Some(r) = &snap.radio else { return String::new() };
    let mut m = String::from("<div class=\"meter\">");
    m.push_str(&charts::meter(
        "Live sessions",
        r.held as u64,
        (r.allowance * r.sessions.max(1)) as u64,
        &format!("{} bytes held, {} sessions", ui::count(r.held as i64), r.sessions),
    ));
    m.push_str(&charts::meter(
        "Ended sessions",
        r.kept as u64,
        r.budget as u64,
        &format!("{} of {} bytes", ui::count(r.kept as i64), ui::count(r.budget as i64)),
    ));
    m.push_str("</div>");
    format!("<section class=\"card\"><header><h2>Room to send</h2></header>{m}</section>")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(at: i64, value: i64) -> Sample {
        Sample { metric: "rx:AXIP-1".into(), at, value }
    }

    #[test]
    fn counters_rise_into_buckets_and_survive_a_restart() {
        let samples = [s(50, 10), s(150, 25), s(250, 40), s(350, 5), s(450, 9)];
        let refs: Vec<&Sample> = samples.iter().collect();
        // Buckets of 100 from 100: the rise to 25 falls in the first, to 40
        // in the second; the restart counted 5 in the third, then 4.
        assert_eq!(counted(&refs, 100, 100, 4), [15, 15, 5, 4]);
        assert_eq!(counted(&refs[..1], 100, 100, 4), [0, 0, 0, 0], "one sample, no rise");
    }

    #[test]
    fn averages_scale_and_round() {
        let samples = [s(100, 1), s(150, 0), s(160, 1), s(250, 1)];
        let refs: Vec<&Sample> = samples.iter().collect();
        assert_eq!(averaged(&refs, 100, 100, 4, 100), [Some(67), Some(100), None, None]);
        assert_eq!(averaged(&refs, 100, 100, 3, 1), [Some(1), Some(1), None]);
        // Sampled at 0, it's 0: down, seen.
        assert_eq!(averaged(&[&s(120, 0)], 100, 100, 2, 100), [Some(0), None]);
    }
}
