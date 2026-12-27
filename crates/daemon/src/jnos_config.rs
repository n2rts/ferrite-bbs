//! `convert-jnos-config`: writes a starting `ferrite.toml` from a JNOS
//! `autoexec.nos`.
//!
//! Each setting carries a comment naming the JNOS line it came from. JNOS
//! features ferrite doesn't have, or does differently, become review notes at
//! the top. Secrets (the APRS-IS passcode) go to a separate secrets file and are
//! never printed.

use std::fmt::Write as _;
use std::net::Ipv4Addr;

/// The result of a conversion.
#[derive(Debug, Clone, Default)]
pub struct Conversion {
    pub config: String,
    /// Contents for the secrets file, if any secret was found.
    pub secrets: Option<String>,
    pub notes: Vec<String>,
}

/// Splits a command line into words, keeping "quoted strings" whole.
/// `s` as a TOML comment can hold it: control characters (a JNOS `escape`
/// line holds one) as `^X`.
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{0}'..='\u{1f}' => format!("^{}", char::from(c as u8 + 64)),
            '\u{7f}' => "^?".to_string(),
            c if c.is_control() => format!("\\u{{{:x}}}", c as u32),
            c => c.to_string(),
        })
        .collect()
}

fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => {
                if quoted {
                    out.push(std::mem::take(&mut cur));
                }
                quoted = !quoted;
            }
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// TOML string literal.
fn q(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn list(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|s| q(s)).collect::<Vec<_>>().join(", "))
}

/// `44.0.0.0 0xff800000` (or a dotted mask) -> `44.0.0.0/9`.
fn mask_to_cidr(addr: &str, mask: &str) -> Option<String> {
    let addr: Ipv4Addr = addr.parse().ok()?;
    let bits = match mask.strip_prefix("0x").or_else(|| mask.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => u32::from(mask.parse::<Ipv4Addr>().ok()?),
    };
    (bits.leading_ones() == bits.count_ones()).then(|| format!("{addr}/{}", bits.count_ones()))
}

/// A `start SERVICE [-4] [PORT]` line's port.
fn port(w: &[String], default: u16) -> u16 {
    w.iter().skip(2).find_map(|a| a.parse().ok()).unwrap_or(default)
}

#[derive(Default)]
struct Seen {
    callsign: Option<String>,
    hierarchy: Option<String>,
    ip: Option<String>,
    access: Vec<String>,
    telnet: Vec<String>,
    smtp: Vec<String>,
    relay: Vec<String>,
    pop3: Vec<String>,
    web: Vec<String>,
    finger: bool,
    register: Option<bool>,
    gateways: Vec<(String, String, String)>,
    holdold: Option<u64>,
    expire_at: Option<String>,
    nr_call: Option<String>,
    /// `motd`.
    motd: Option<String>,
    /// `ax25 bbscall` and `ax25 alias`.
    mailbox_calls: Vec<String>,
    nr_alias: Option<String>,
    nr: Vec<(&'static str, String, String)>,
    /// `netrom nodefilter add`: the neighbors named.
    nr_filter: Vec<String>,
    /// `mbox mailfor <seconds>`, and where it came from.
    mail_for: Option<(String, String)>,
    /// `mbox mailfor exclude`.
    mail_for_exclude: Vec<String>,
    /// `mbox mport <iface> on|off`: each port, and whether it was on.
    mail_for_ports: Vec<(String, bool)>,
    /// Name, peer, the call on the attach line, and the line number.
    axip: Vec<(String, String, Option<String>, usize)>,
    ax25: Vec<(&'static str, String, String)>,
    aprs_server: Option<String>,
    aprs_call: Option<String>,
    aprs_passcode: Option<String>,
    aprs_filter: Option<String>,
    aprs_pos: Option<String>,
    aprs_status: Option<String>,
    aprs_interval: Option<String>,
    aprs_log: bool,
    wp_dest: Vec<String>,
    wp_update: Option<String>,
    wp_age: Option<String>,
    convers_host: Option<String>,
    convers_channel: Option<String>,
    convers_link: Option<String>,
}

pub fn convert(autoexec: &str) -> Conversion {
    convert_with_secrets(autoexec, "secrets.toml")
}

/// [`convert`], naming `secrets_file` (as the config should say it:
/// relative to the config's directory, or absolute) as the secrets file
/// (F80).
pub fn convert_with_secrets(autoexec: &str, secrets_file: &str) -> Conversion {
    let mut s = Seen::default();
    let mut notes: Vec<String> = Vec::new();
    let mut note = |n: usize, msg: &str| notes.push(format!("line {n}: {}", printable(msg)));

    for (i, raw) in autoexec.lines().enumerate() {
        let n = i + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let w = words(line);
        let lw: Vec<String> = w.iter().map(|x| x.to_ascii_lowercase()).collect();
        let at = |k: usize| lw.get(k).map(String::as_str).unwrap_or("");
        let arg = |k: usize| w.get(k).cloned().unwrap_or_default();
        let src =
            format!("{} (line {n})", line.split_whitespace().take(3).collect::<Vec<_>>().join(" "));
        match (at(0), at(1)) {
            ("ip", "address") => s.ip = Some(arg(2)),
            ("ax25", "mycall") => s.callsign = Some(arg(2).to_ascii_uppercase()),
            // Direct AX.25 connections to these are the mailbox in JNOS.
            ("ax25", "bbscall" | "alias") => s.mailbox_calls.push(arg(2).to_ascii_uppercase()),
            // Callers leave the sysop a message there; there's no console.
            ("ax25", "ttycall") => {
                s.nr.push(("ttylink_call", q(&arg(2).to_ascii_uppercase()), src))
            }
            ("ax25", "maxframe") => s.ax25.push(("maxframe", arg(2), src)),
            ("ax25", "paclen") => s.ax25.push(("paclen", arg(2), src)),
            ("ax25", "irtt") => s.ax25.push(("t1_ms", arg(2), src)),
            ("ax25", "retries") => s.ax25.push(("retries", arg(2), src)),
            ("ax25", "version") if arg(2) != "2" => {
                note(n, "only AX.25 v2.0 link behavior is implemented")
            }
            ("mbox", "haddress") => s.hierarchy = Some(arg(2).to_ascii_uppercase()),
            ("mbox", "register") => s.register = Some(at(2) == "on"),
            ("motd", _) => s.motd = Some(arg(1)),
            ("mbox", "alias") => {
                let name = arg(2).to_ascii_uppercase();
                let cmd = words(&arg(3));
                match cmd.first().map(|c| c.to_ascii_lowercase()).as_deref() {
                    Some("finger") => {
                        let target = cmd.get(1).cloned().unwrap_or_default();
                        if target.starts_with('^') {
                            note(
                                n,
                                &format!(
                                    "gateway {name}: the leading ^ in the finger target was dropped; check it"
                                ),
                            );
                        }
                        s.gateways.push((
                            name,
                            "finger".into(),
                            target.trim_start_matches('^').to_string(),
                        ));
                    }
                    Some("telnet") => {
                        let host = cmd.get(1).cloned().unwrap_or_default();
                        let target = match cmd.get(2) {
                            Some(p) => format!("{host}:{p}"),
                            None => host,
                        };
                        s.gateways.push((name, "telnet".into(), target));
                    }
                    _ => note(
                        n,
                        &format!("mbox alias {name}: only finger and telnet gateways convert"),
                    ),
                }
            }
            ("mbox", "password" | "secure" | "attend") => {}
            ("mbox", "mailfor") => match at(2) {
                "exclude" => {
                    s.mail_for_exclude.extend(w.iter().skip(3).map(|a| a.to_ascii_lowercase()))
                }
                "watch" => note(
                    n,
                    "mbox mailfor watch lights JNOS's console status line; there's no console",
                ),
                "now" | "on" | "off" => {}
                secs if !secs.is_empty() && secs.bytes().all(|b| b.is_ascii_digit()) => {
                    s.mail_for = Some((secs.to_string(), src))
                }
                _ => note(n, "mbox mailfor: not understood"),
            },
            ("mbox", "mport") if !arg(2).is_empty() => {
                s.mail_for_ports.push((arg(2), at(3) != "off"))
            }
            ("mbox", "winlinkcalls") => note(n, "Winlink isn't supported yet"),
            ("mbox", _) => {}
            ("tcp", "access") if at(2) == "permit" => {
                if arg(3).starts_with("169.254.") {
                    note(
                        n,
                        &format!(
                            "access entry {} is a link-local (tunnel) address; it may only make sense while JNOS runs",
                            arg(3)
                        ),
                    );
                }
                s.access.push(arg(3));
            }
            ("tcp", _) => {}
            ("smtp", "relay") if at(2) == "add" => match mask_to_cidr(&arg(3), &arg(4)) {
                Some(c) => s.relay.push(c),
                None => note(n, "smtp relay entry not understood"),
            },
            ("smtp", "sendlzw" | "reclzw") => {
                note(n, "JNOS LZW compression for SMTP isn't offered (XLZW is declined)")
            }
            ("smtp", "gateway") => {}
            ("smtp", _) => {}
            ("start", "telnet") => s.telnet.push(format!("0.0.0.0:{}", port(&w, 23))),
            ("start", "smtp") => s.smtp.push(format!("0.0.0.0:{}", port(&w, 25))),
            ("start", "pop3") => s.pop3.push(format!("0.0.0.0:{}", port(&w, 110))),
            ("start", "httpvnc" | "http") => {
                s.web.push(format!("0.0.0.0:{}", port(&w, 80)));
                note(n, "the web interface is ferrite's own, not httpvnc");
            }
            ("start", "finger") => s.finger = true,
            ("start", "ax25" | "netrom" | "forward" | "smtp_client") => {}
            ("start", "convers") => note(
                n,
                "`start convers` (JNOS's convers server) has no equivalent: users chat with CONV and IRC, and [convers] link joins the network",
            ),
            ("start", other) => note(n, &format!("`start {other}` has no equivalent yet")),
            ("bulletin", "holdold") => s.holdold = arg(2).parse().ok(),
            ("bulletin", _) => {}
            ("at", _) => {
                let job = arg(2).to_ascii_lowercase();
                let t = arg(1);
                if job.starts_with("expire")
                    && s.expire_at.is_none()
                    && t.len() == 4
                    && t.bytes().all(|b| b.is_ascii_digit())
                {
                    s.expire_at = Some(format!("{}:{}", &t[..2], &t[2..]));
                } else if job.starts_with("expire") {
                } else if job.starts_with("mbox kick") {
                    note(n, "MBOX KICK: forwarding runs every [forward] interval_minutes instead");
                } else if job.starts_with("wp") {
                    note(n, "WP kicks: White Pages updates run every [wp] update_hours instead");
                } else if job.contains("master.log") {
                    note(
                        n,
                        "the APRS log is rotated by size ([aprs] log_max_bytes); the cron-style truncation isn't needed",
                    );
                } else if job.contains(".usr") {
                    note(n, "JNOS read-state files: ferrite keeps read state in its database");
                } else {
                    note(n, &format!("`at` job not converted: {}", arg(2)));
                }
            }
            ("attach", "axip") => {
                s.axip.push((arg(2), arg(4), w.get(5).map(|c| c.to_ascii_uppercase()), n))
            }
            ("attach", "tun") => {
                note(n, "the tun interface goes away: ferrite uses the host's network stack")
            }
            ("attach", "netrom") => {}
            ("attach", other) => note(n, &format!("`attach {other}` ports aren't supported yet")),
            ("netrom", "call") => s.nr_call = Some(arg(2).to_ascii_uppercase()),
            ("netrom", "alias") => s.nr_alias = Some(arg(2).to_ascii_uppercase()),
            ("netrom", "interface") => s.nr.push(("port_quality", arg(3), src)),
            ("netrom", "minquality") => s.nr.push(("min_quality", arg(2), src)),
            ("netrom", "nodetimer") => {
                let mins = arg(2)
                    .parse::<u64>()
                    .map(|secs| secs.div_ceil(60).max(1).to_string())
                    .unwrap_or_default();
                s.nr.push(("broadcast_minutes", mins, src));
            }
            ("netrom", "obsoinit") => s.nr.push(("obsolescence", arg(2), src)),
            ("netrom", "obsominbc") => s.nr.push(("min_obsolescence_broadcast", arg(2), src)),
            ("netrom", "ttl") => s.nr.push(("ttl", arg(2), src)),
            ("netrom", "window") => s.nr.push(("window", arg(2), src)),
            ("netrom", "irtt") => {
                let secs = arg(2)
                    .parse::<u64>()
                    .map(|ms| ms.div_ceil(1000).max(1).to_string())
                    .unwrap_or_default();
                s.nr.push(("timeout_seconds", secs, src));
            }
            ("netrom", "retries") => s.nr.push(("retries", arg(2), src)),
            ("netrom", "g8bpq") => s.nr.push(("g8bpq", (at(2) == "on").to_string(), src)),
            ("netrom", "nodefilter") => match at(2) {
                "mode" if matches!(at(3), "none" | "accept" | "reject") => {
                    s.nr.push(("node_filter", q(at(3)), src))
                }
                // The neighbor; ferrite's ports each have one, so the
                // interface adds nothing.
                "add" if !arg(3).is_empty() => s.nr_filter.push(arg(3).to_ascii_uppercase()),
                "drop" => {
                    let gone = arg(3);
                    s.nr_filter.retain(|c| !c.eq_ignore_ascii_case(&gone))
                }
                _ => note(n, "netrom nodefilter: not understood"),
            },
            ("netrom", _) => {}
            ("aprs", "server") if at(2) == "add" => {
                s.aprs_server = Some(format!("{}:{}", arg(3), arg(4)))
            }
            ("aprs", "logon") if at(2) == "call" => {
                s.aprs_call = Some(arg(3).to_ascii_uppercase());
                if w.get(4)
                    .is_some_and(|p| p.trim_start_matches('-').bytes().all(|b| b.is_ascii_digit()))
                {
                    s.aprs_passcode = w.get(4).cloned();
                } else {
                    note(
                        n,
                        "no APRS passcode given (JNOS computes it); ferrite computes it the same way unless the secrets file sets aprs_passcode",
                    );
                }
            }
            ("aprs", "logon") if at(2) == "passcode" || at(2) == "pass" => {
                s.aprs_passcode = w.get(3).cloned()
            }
            ("aprs", "logon") if at(2) == "filter" => s.aprs_filter = Some(w[3..].join(" ")),
            ("aprs", "bc") if at(2) == "pos" => s.aprs_pos = Some(arg(3)),
            ("aprs", "bc") if at(2) == "stat" => s.aprs_status = Some(arg(3)),
            ("aprs", "bc") if at(2) == "timer" => s.aprs_interval = Some(arg(3)),
            ("aprs", "log") => s.aprs_log = true,
            ("aprs", _) => {}
            ("wp", "destinations") => {
                s.wp_dest = w[2..].iter().map(|d| d.to_ascii_uppercase()).collect()
            }
            ("wp", "update") => s.wp_update = Some(arg(2)),
            ("wp", "age") => s.wp_age = Some(arg(2)),
            ("wp", _) => {}
            ("convers", "host") => s.convers_host = w.get(2).cloned(),
            // AX.25 callers to it go straight into chat.
            ("convers", "mycall") if !arg(2).is_empty() => {
                s.nr.push(("convers_call", q(&arg(2).to_ascii_uppercase()), src))
            }
            ("convers", "channel") => s.convers_channel = w.get(2).cloned(),
            ("convers", "link") => match (w.get(2), w.get(3)) {
                (Some(host), Some(port)) if s.convers_link.is_none() => {
                    s.convers_link = Some(format!("{host}:{port}"));
                }
                (Some(host), None) if s.convers_link.is_none() => {
                    s.convers_link = Some(format!("{host}:3600"));
                }
                _ => note(n, "only one convers link is kept: ferrite links to one hub"),
            },
            ("convers", _) => {}
            ("domain", "addserver") => note(n, "DNS: ferrite uses the host's resolver settings"),
            ("domain", _) => {}
            ("popmail", _) | ("hostname", _) => {}
            // Nothing to convert, deliberately. Each group says why; anything
            // else is noted below.
            // AX.25 tuning ferrite's link sets itself, or doesn't model
            // (maxframe, paclen, irtt, and retries convert, above).
            ("ax25", "version" | "blimit" | "hsize" | "pthresh" | "t2" | "t3" | "t4")
            | ("ax25", "timertype" | "window" | "filter") => {}
            // The host's IP stack, interfaces, and routing (operations.md,
            // section 4).
            ("ifconfig", _) | ("ip", _) | ("route", _) | ("rip", _) | ("mode", _) => {}
            // Console settings, and commands JNOS runs once at start.
            ("eol" | "escape" | "history" | "hop" | "host" | "ping" | "shell" | "strace", _) => {}
            // Services ferrite doesn't offer, already noted by their `start`
            // line (ftp), or its own web interface (http).
            ("ftype" | "ftptdisc" | "http" | "lzw", _) => {}
            // `attended off`: OP answers that the sysop isn't at the keyboard.
            ("attended", _) => {}
            // BID history is kept for good here; JNOS forgets BIDs after oldbid's days.
            ("oldbid", _) => {}
            ("third-party", _) => note(
                n,
                "third-party isn't converted: check what it allows in JNOS (SMTP relaying is [smtp] relay)",
            ),
            // Anything not handled above is said so: a line skipped without
            // a word is how a feature goes missing (F-parity).
            _ => note(
                n,
                &format!(
                    "`{}` isn't converted; check whether the station depends on it",
                    w.iter().take(2).cloned().collect::<Vec<_>>().join(" ")
                ),
            ),
        }
    }

    // JNOS takes the call on the attach line as the port's own link address,
    // which stations set either way: the partner's node call (as seen on a
    // live station) or the station's own call. The station's own can't be
    // the neighbor.
    let own = s.callsign.as_deref().map(|c| c.split('-').next().unwrap_or(c).to_string());
    for (name, _, neighbor, n) in &mut s.axip {
        let base = neighbor.as_deref().map(|c| c.split('-').next().unwrap_or(c));
        if base.is_some() && base == own.as_deref() {
            notes.push(format!(
                "line {n}: attach axip {}: {} is this station's own call, not the neighbor: \
                 set [[axip]] neighbor to the partner's node call",
                printable(name),
                printable(neighbor.as_deref().unwrap_or_default())
            ));
            *neighbor = None;
        }
    }

    // Write the config.
    let mut c = String::new();
    let _ = writeln!(c, "# ferrite-bbs configuration converted from a JNOS autoexec.nos.");
    let _ = writeln!(
        c,
        "# Review the notes below, then: ferrite-bbs --config <this file> check-config"
    );
    if !notes.is_empty() {
        let _ = writeln!(c, "#\n# Review notes:");
        for nt in &notes {
            let _ = writeln!(c, "#   {nt}");
        }
    }
    let _ = writeln!(c, "\n[station]");
    match &s.callsign {
        Some(cs) => {
            let _ = writeln!(c, "callsign = {}   # ax25 mycall", q(cs));
        }
        None => {
            let _ = writeln!(c, "callsign = \"Q1ABC\"   # FIXME: no `ax25 mycall` found");
        }
    }
    if let Some(h) = &s.hierarchy {
        let _ = writeln!(c, "hierarchy = {}   # mbox haddress", q(h));
    }
    let _ = writeln!(c, "# hostname = \"bbs.example.org\"   # set if the station has a DNS name");

    let secrets = s.aprs_passcode.as_ref().map(|p| format!("# Secrets for ferrite-bbs. Keep this file readable only by the daemon (chmod 600).\naprs_passcode = {p}\n"));
    let _ = writeln!(c, "\n[paths]");
    let _ = writeln!(c, "# data_dir = \"/var/lib/ferrite-bbs\"");
    if secrets.is_some() {
        let _ = writeln!(c, "secrets_file = {}   # written with this file", q(secrets_file));
    } else {
        let _ = writeln!(c, "# secrets_file = \"secrets.toml\"");
    }
    let _ = writeln!(c, "routes_file = \"routes.toml\"   # from: ferrite-bbs translate-jnos");

    if !s.access.is_empty() {
        let mut permit = s.access.clone();
        for local in ["127.0.0.0/8", "::1/128"] {
            if !permit.iter().any(|p| p == local) {
                permit.push(local.into());
            }
        }
        let _ = writeln!(
            c,
            "\n[access]\npermit = {}   # tcp access permit (and the local host)",
            list(&permit)
        );
    }
    let section = |c: &mut String, name: &str, listen: &[String], from: &str| {
        if !listen.is_empty() {
            let _ = writeln!(c, "\n[{name}]\nlisten = {}   # {from}", list(listen));
        }
    };
    section(&mut c, "telnet", &s.telnet, "start telnet");
    if !s.smtp.is_empty() || !s.relay.is_empty() {
        let _ = writeln!(c, "\n[smtp]");
        if !s.smtp.is_empty() {
            let _ = writeln!(c, "listen = {}   # start smtp", list(&s.smtp));
        }
        if !s.relay.is_empty() {
            let _ = writeln!(c, "relay = {}   # smtp relay add", list(&s.relay));
        }
    }
    section(&mut c, "pop3", &s.pop3, "start pop3");
    section(&mut c, "web", &s.web, "start httpvnc");
    if s.finger {
        section(&mut c, "finger", &["0.0.0.0:79".to_string()], "start finger");
    }

    let _ = writeln!(c, "\n[mailbox]");
    let _ = writeln!(c, "guest_login = {}   # mbox register", s.register.unwrap_or(true));
    if let Some(m) = s.motd.as_deref().filter(|m| !m.trim().is_empty()) {
        let _ = writeln!(c, "motd = {}   # motd", q(m));
    }
    for (name, kind, target) in &s.gateways {
        let _ = writeln!(
            c,
            "\n[[mailbox.gateway]]   # mbox alias {name}\nname = {}\nkind = {}\ntarget = {}",
            q(name),
            q(kind),
            q(target)
        );
    }

    if let Some(d) = s.holdold {
        let _ = writeln!(c, "\n[forward]\nhold_older_than_days = {d}   # bulletin holdold");
    }
    if let Some(at) = &s.expire_at {
        let _ = writeln!(
            c,
            "\n[expire]\nat = {}   # at ... expire\n# bulletin_days = 30   # JNOS sets this per area; check",
            q(at)
        );
    }

    if s.nr_call.is_some() {
        let _ = writeln!(c, "\n[netrom]");
        if let Some(cs) = &s.nr_call {
            let _ = writeln!(c, "call = {}   # netrom call", q(cs));
        }
        if let Some(a) = &s.nr_alias {
            let _ = writeln!(c, "alias = {}   # netrom alias", q(a));
        }
        if !s.mailbox_calls.is_empty() {
            let calls: Vec<String> = s.mailbox_calls.iter().map(|c| q(c)).collect();
            let _ =
                writeln!(c, "mailbox_calls = [{}]   # ax25 bbscall, ax25 alias", calls.join(", "));
        }
        for (k, v, from) in &s.nr {
            if !v.is_empty() {
                let _ = writeln!(c, "{k} = {v}   # {from}");
            }
        }
        if !s.nr_filter.is_empty() {
            let calls: Vec<String> = s.nr_filter.iter().map(|c| q(c)).collect();
            let _ = writeln!(
                c,
                "node_filter_neighbors = [{}]   # netrom nodefilter add",
                calls.join(", ")
            );
        }
        // "Mail for:" beacons, on the ports JNOS sent them on. With every
        // port switched off it sent none, so they're left off here too.
        if let Some((secs, from)) = &s.mail_for {
            let on: Vec<String> =
                s.mail_for_ports.iter().filter(|(_, on)| *on).map(|(p, _)| q(p)).collect();
            let all_off = !s.mail_for_ports.is_empty() && on.is_empty();
            if all_off {
                let _ = writeln!(
                    c,
                    "# mail_for_seconds = {secs}   # {from}: JNOS sent none, every mbox mport was off"
                );
            } else if secs != "0" {
                let _ = writeln!(c, "mail_for_seconds = {secs}   # {from}");
                if !on.is_empty() {
                    let _ = writeln!(c, "mail_for_ports = [{}]   # mbox mport", on.join(", "));
                }
            }
            if !s.mail_for_exclude.is_empty() {
                let areas: Vec<String> = s.mail_for_exclude.iter().map(|a| q(a)).collect();
                let _ = writeln!(
                    c,
                    "{}mail_for_exclude = [{}]   # mbox mailfor exclude",
                    if all_off { "# " } else { "" },
                    areas.join(", ")
                );
            }
        }
    }
    for (name, peer, neighbor, _) in &s.axip {
        let _ = writeln!(
            c,
            "\n[[axip]]   # attach axip {name}\nname = {}\nkind = \"ip\"\npeer = {}",
            q(name),
            q(peer)
        );
        if let Some(ip) = &s.ip {
            let _ =
                writeln!(c, "source = {}   # ip address: what the partner's AXIP points at", q(ip));
        }
        match neighbor {
            Some(nb) => {
                let _ = writeln!(c, "neighbor = {}", q(nb));
            }
            None => {
                let _ = writeln!(
                    c,
                    "neighbor = \"Q2XYZ-7\"   # FIXME: the partner's node call (not on the attach line)"
                );
            }
        }
        for (k, v, from) in &s.ax25 {
            let _ = writeln!(c, "{k} = {v}   # {from}");
        }
    }

    if s.aprs_server.is_some() {
        let _ = writeln!(c, "\n[aprs]");
        if let Some(v) = &s.aprs_server {
            let _ = writeln!(c, "server = {}   # aprs server add", q(v));
        }
        if let Some(v) = &s.aprs_call {
            let _ = writeln!(c, "callsign = {}   # aprs logon call", q(v));
        }
        if let Some(v) = &s.aprs_filter {
            let _ = writeln!(c, "filter = {}   # aprs logon filter", q(v));
        }
        if s.aprs_log {
            let _ = writeln!(c, "log = \"aprs.log\"   # aprs log (now rotated by size)");
        }
        let _ = writeln!(c, "\n[aprs.beacon]");
        if let Some(v) = &s.aprs_interval {
            let _ = writeln!(c, "interval_minutes = {v}   # aprs bc timer");
        }
        if let Some(v) = &s.aprs_pos {
            let _ = writeln!(c, "position = {}   # aprs bc pos", q(v));
        }
        if let Some(v) = &s.aprs_status {
            let _ = writeln!(c, "status = {}   # aprs bc stat", q(v));
        }
    }

    if s.convers_host.is_some() || s.convers_link.is_some() {
        let _ = writeln!(c, "\n[convers]");
        if let Some(v) = &s.convers_host {
            let _ = writeln!(c, "host = {}   # convers host", q(v));
        }
        if let Some(v) = &s.convers_link {
            let _ = writeln!(c, "link = {}   # convers link", q(v));
        }
        if let Some(v) = s.convers_channel.as_ref().filter(|v| v.parse::<u16>().is_ok()) {
            let _ = writeln!(c, "default_channel = {v}   # convers channel");
        }
    }

    if !s.wp_dest.is_empty() {
        let _ = writeln!(c, "\n[wp]\ndestinations = {}   # wp destinations", list(&s.wp_dest));
        if let Some(v) = &s.wp_update {
            let _ = writeln!(c, "update_hours = {v}   # wp update");
        }
        if let Some(v) = &s.wp_age {
            let _ = writeln!(c, "age_days = {v}   # wp age");
        }
    }

    Conversion { config: c, secrets, notes }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTOEXEC: &str = r#"
# a comment
ip address       44.0.0.10
ax25 mycall      q1abc
motd             "Welcome to Q1ABC: the NTS desk is open"
ax25 bbscall     q1abc-4
ax25 alias       bbsabc
ax25 ttycall     q1abc-1
ax25 maxframe    7
ax25 irtt        2500
attach tun tun0 1420 0
attach axip TO-Q2 1024 44.0.0.1 q2xyz-7
tcp access permit 44.0.0.0/9      all
tcp access permit 44.128.0.0/10   all
netrom call       Q1ABC-7
netrom alias      QABC
netrom interface  TO-Q2 203
netrom nodetimer  900
netrom irtt       45000
netrom g8bpq      on
netrom nodefilter mode reject
netrom nodefilter add Q5JKL-7 TO-Q2
smtp relay add   44.0.0.0   0xff800000
smtp sendlzw     on
mbox register    on
mbox haddress    Q1ABC.#NYC.NY.USA.NOAM
mbox mailfor     600
mbox mailfor exclude hold nts_log
mbox mport       TO-Q2 on
mbox alias WX    "finger ^nyc@weather.example.org"
mbox alias DX    "telnet dx.example.org 7300"
bulletin holdold  30
aprs server add  aprs.example.org 14580
aprs logon call  Q1ABC-4 12345
aprs logon filter r/41/-73/50
aprs bc pos      "4103.  N/07348.  WB"
aprs bc stat     "Q1ABC-4 BBS"
aprs bc timer    10
wp destinations  q2xyz
wp update        12
convers host     q1abc
convers mycall   q1abc-11
convers channel  68
convers link     44.0.0.2 3600 Hub_X
start convers
start telnet  -4 2300
start smtp    -4 25
start smtp    -4 2525
start pop3    -4 1100
start httpvnc -4 8000
start finger
start ftp
at 0215 "expire 24+"
at now+0001 "MBOX KICK+"
"#;

    #[test]
    fn converts_and_loads() {
        let conv = convert(AUTOEXEC);
        let cfg: ferrite_config::Config =
            toml::from_str(&conv.config).unwrap_or_else(|e| panic!("{e}\n{}", conv.config));
        assert_eq!(cfg.station.callsign.to_string(), "Q1ABC");
        assert_eq!(cfg.station.hierarchy.as_deref(), Some("Q1ABC.#NYC.NY.USA.NOAM"));
        assert_eq!(cfg.telnet.listen, vec!["0.0.0.0:2300".parse().unwrap()]);
        assert_eq!(cfg.smtp.listen.len(), 2);
        assert_eq!(cfg.smtp.relay[0].to_string(), "44.0.0.0/9");
        assert_eq!(cfg.pop3.listen[0].port(), 1100);
        assert_eq!(cfg.web.listen[0].port(), 8000);
        assert_eq!(cfg.finger.listen[0].port(), 79);
        assert_eq!(cfg.mailbox.gateway.len(), 2);
        assert_eq!(cfg.mailbox.gateway[0].target, "nyc@weather.example.org");
        assert_eq!(cfg.mailbox.gateway[1].target, "dx.example.org:7300");
        assert_eq!(cfg.forward.hold_older_than_days, 30);
        assert_eq!(cfg.expire.at, "02:15");
        assert_eq!(cfg.netrom.call.as_deref(), Some("Q1ABC-7"));
        assert_eq!(cfg.netrom.mailbox_calls, ["Q1ABC-4", "BBSABC"]);
        assert_eq!(cfg.mailbox.motd.as_deref(), Some("Welcome to Q1ABC: the NTS desk is open"));
        assert_eq!(
            (cfg.netrom.port_quality, cfg.netrom.broadcast_minutes, cfg.netrom.timeout_seconds),
            (203, 15, 45)
        );
        let ax = &cfg.axip[0];
        assert_eq!(
            (ax.peer.as_str(), ax.neighbor.as_str(), ax.maxframe, ax.t1_ms),
            ("44.0.0.1", "Q2XYZ-7", 7, 2500)
        );
        assert_eq!(ax.source, Some("44.0.0.10".parse().unwrap()));
        assert_eq!(cfg.aprs.server.as_deref(), Some("aprs.example.org:14580"));
        assert_eq!(cfg.aprs.beacon.position.as_deref(), Some("4103.  N/07348.  WB"));
        assert_eq!(cfg.wp.destinations, vec!["Q2XYZ"]);
        // The convers link. Which address it comes from is the host's
        // routing's choice (docs/operations.md), so no source is written.
        assert_eq!(cfg.convers.host.as_deref(), Some("q1abc"));
        assert_eq!(cfg.convers.link.as_deref(), Some("44.0.0.2:3600"));
        assert_eq!(cfg.convers.default_channel, 68);
        assert_eq!((cfg.convers.source, cfg.aprs.source), (None, None));
        assert!(cfg.access.permit.iter().any(|p| p.to_string() == "127.0.0.0/8"));
        // The node's G8BPQ mode, node filter, ttylink call, and "Mail for:"
        // beacons.
        let nr = &cfg.netrom;
        assert!(nr.g8bpq);
        assert_eq!(nr.node_filter, ferrite_config::NodeFilterMode::Reject);
        assert_eq!(nr.node_filter_neighbors, ["Q5JKL-7"]);
        assert_eq!(nr.ttylink_call.as_deref(), Some("Q1ABC-1"));
        assert_eq!(nr.convers_call.as_deref(), Some("Q1ABC-11"));
        assert_eq!(nr.mail_for_seconds, 600);
        assert_eq!(nr.mail_for_ports, ["TO-Q2"]);
        assert_eq!(nr.mail_for_exclude, ["hold", "nts_log"]);

        // The passcode goes to the secrets file only.
        assert!(!conv.config.contains("12345"), "no secret in the config");
        assert_eq!(
            conv.secrets.as_deref().map(|s| s.contains("aprs_passcode = 12345")),
            Some(true)
        );
        // Unsupported things are noted.
        for needle in
            ["LZW", "start ftp", "start convers", "MBOX KICK", "tun interface", "the leading ^"]
        {
            assert!(
                conv.notes.iter().any(|n| n.contains(needle)),
                "note about {needle}: {:#?}",
                conv.notes
            );
        }
    }

    /// "Mail for:" beacons JNOS was set to send with every port switched off
    /// (`mbox mport ... off`) went nowhere, so they stay off, said so.
    #[test]
    fn mail_for_with_every_port_off_stays_off() {
        let conv = convert(
            "ax25 mycall Q1ABC
ip address 44.0.0.10
attach axip TO-Q2 1024 44.0.0.1 Q2XYZ-7
             netrom call Q1ABC-7
mbox mailfor 600
mbox mport TO-Q2 off
",
        );
        let cfg: ferrite_config::Config = toml::from_str(&conv.config).unwrap_or_else(|e| {
            panic!(
                "{e}
{}",
                conv.config
            )
        });
        assert_eq!(cfg.netrom.mail_for_seconds, 0);
        assert!(
            conv.config.contains("JNOS sent none, every mbox mport was off"),
            "{}",
            conv.config
        );
    }

    /// Every line is converted, set aside on purpose, or noted: none is
    /// skipped without a word (that's how a feature goes missing). A note
    /// quoting a control character still makes a config that loads.
    /// The call on `attach axip` is the port's own link address to JNOS: a
    /// station can put its own call there, and that's never the neighbor.
    #[test]
    fn the_station_s_own_call_on_attach_axip_isnt_the_neighbor() {
        let conv = convert(
            "ax25 mycall Q1ABC\nip address 44.0.0.10\nattach axip TO-Q2 1024 44.0.0.1 Q1ABC\n",
        );
        let cfg: ferrite_config::Config =
            toml::from_str(&conv.config).unwrap_or_else(|e| panic!("{e}\n{}", conv.config));
        assert!(conv.config.contains("FIXME: the partner's node call"), "{}", conv.config);
        assert_eq!(cfg.axip[0].neighbor.as_str(), "Q2XYZ-7", "the placeholder");
        assert!(
            conv.notes.iter().any(|n| n.starts_with("line 3:") && n.contains("own call")),
            "{:?}",
            conv.notes
        );
        // Another SSID of the station's call is still its own.
        let conv = convert("ax25 mycall Q1ABC\nattach axip TO-Q2 1024 44.0.0.1 Q1ABC-7\n");
        assert!(conv.notes.iter().any(|n| n.contains("own call")), "{:?}", conv.notes);
    }

    #[test]
    fn nothing_is_skipped_silently() {
        let conv = convert(&format!("{AUTOEXEC}frobnicate on\nescape \u{1b}\nwidget mode fast\n"));
        for needle in ["`frobnicate on` isn't converted", "`widget mode` isn't converted"] {
            assert!(conv.notes.iter().any(|n| n.contains(needle)), "{needle}: {:?}", conv.notes);
        }
        assert!(!conv.notes.iter().any(|n| n.contains("escape")), "escape is set aside on purpose");
        let bad = convert("frobnicate \u{1b}x\n");
        assert!(bad.notes.iter().any(|n| n.contains("frobnicate ^[x")), "{:?}", bad.notes);
        assert!(!bad.config.chars().any(|c| c.is_control() && c != '\n'));
    }

    #[test]
    fn helpers() {
        assert_eq!(mask_to_cidr("44.128.0.0", "0xffc00000").as_deref(), Some("44.128.0.0/10"));
        assert_eq!(mask_to_cidr("10.0.0.0", "255.0.0.0").as_deref(), Some("10.0.0.0/8"));
        assert_eq!(mask_to_cidr("10.0.0.0", "0x00ff00ff"), None, "not a prefix mask");
        assert_eq!(
            words(r#"mbox alias WX "finger ^a@b""#),
            vec!["mbox", "alias", "WX", "finger ^a@b"]
        );
    }
}
