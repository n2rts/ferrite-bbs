//! The page frame, and the pieces pages are built from: the layout and its
//! navigation, the theme, cards, tiles, badges, the pager, times. Every
//! value shown is escaped by the caller or here; nothing writes a `style`
//! attribute or an inline script, which the Content-Security-Policy
//! forbids (`security_headers`).

use std::fmt::Write as _;
use std::sync::LazyLock;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

use crate::{Login, Web, esc, seg};

/// The stylesheet, the script (enhancements only: every page works
/// without it), and the station's icon.
pub(crate) const CSS: &str = include_str!("../static/app.css");
pub(crate) const JS: &str = include_str!("../static/app.js");
pub(crate) const ICON: &str = include_str!("../static/icon.svg");

/// A short hash of an asset, for its URL: a new build's file gets a new
/// URL, so a long cache never serves a stale one. A hash of the contents,
/// not the build's version, which the public pages don't show.
fn version(bytes: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:012x}", h >> 16)
}

static CSS_VERSION: LazyLock<String> = LazyLock::new(|| version(CSS));
static JS_VERSION: LazyLock<String> = LazyLock::new(|| version(JS));
static ICON_VERSION: LazyLock<String> = LazyLock::new(|| version(ICON));

/// The policy every response carries: this server's own stylesheet,
/// script, and images; no inline styles or scripts; forms only to here;
/// never in a frame.
pub(crate) const CSP: &str = "default-src 'none'; style-src 'self'; script-src 'self'; \
     img-src 'self' data:; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; \
     base-uri 'none'";

/// Adds the security headers to a response.
pub(crate) fn security_headers(headers: &mut HeaderMap) {
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
}

/// A static asset: the stylesheet, the script, or the icon, cached for a
/// year (its URL changes with it).
pub(crate) fn asset(name: &str) -> Response {
    let (body, kind) = match name {
        "app.css" => (CSS, "text/css; charset=utf-8"),
        "app.js" => (JS, "text/javascript; charset=utf-8"),
        "icon.svg" => (ICON, "image/svg+xml"),
        _ => return (StatusCode::NOT_FOUND, "no such file").into_response(),
    };
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        body,
    )
        .into_response()
}

/// The viewer's theme: the system's unless they chose one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Theme {
    #[default]
    Auto,
    Light,
    Dark,
}

impl Theme {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// What a page needs to know of its request, set for each one by the
/// access layer: the viewer's theme, and the page's own path (for the
/// theme form to come back to).
#[derive(Debug, Clone, Default)]
pub(crate) struct RequestCx {
    pub theme: Theme,
    pub path: String,
}

tokio::task_local! {
    pub(crate) static REQUEST: RequestCx;
}

fn request() -> RequestCx {
    REQUEST.try_with(Clone::clone).unwrap_or_default()
}

/// The theme cookie's name.
pub(crate) const THEME_COOKIE: &str = "ferrite_theme";

/// Where a page belongs in the navigation, to mark it current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Nav {
    Station,
    Overview,
    Partners,
    Sessions,
    Logs,
    Node,
    Areas,
    MyMail,
    Sent,
    Search,
    Send,
    Settings,
    Users,
    Queue,
    Held,
}

/// One page's frame: its title, where it is, and what goes in its head.
#[derive(Debug, Clone)]
pub(crate) struct Page<'a> {
    pub title: &'a str,
    pub nav: Nav,
    /// A line under the title, as HTML.
    pub sub: String,
    /// Buttons beside the title, as HTML.
    pub actions: String,
    /// A path above the title, as HTML.
    pub crumbs: String,
    /// A reading width rather than the full one.
    pub narrow: bool,
}

impl<'a> Page<'a> {
    pub(crate) fn new(title: &'a str, nav: Nav) -> Self {
        Self {
            title,
            nav,
            sub: String::new(),
            actions: String::new(),
            crumbs: String::new(),
            narrow: false,
        }
    }

    pub(crate) fn sub(mut self, html: String) -> Self {
        self.sub = html;
        self
    }

    pub(crate) fn actions(mut self, html: String) -> Self {
        self.actions = html;
        self
    }

    pub(crate) fn crumbs(mut self, html: String) -> Self {
        self.crumbs = html;
        self
    }

    pub(crate) fn narrow(mut self) -> Self {
        self.narrow = true;
        self
    }
}

/// The station's mark: a mast and its waves, in the text color.
const MARK: &str = "<svg viewBox=\"0 0 24 24\" aria-hidden=\"true\" fill=\"none\" \
     stroke=\"currentColor\" stroke-width=\"1.8\" stroke-linecap=\"round\" stroke-linejoin=\"round\">\
     <path d=\"M12 10v11M8.5 21h7M12 10l-3.5 11M12 10l3.5 11\"/>\
     <path d=\"M8.5 6.5a5 5 0 0 0 0 7M15.5 6.5a5 5 0 0 1 0 7M5.5 3.5a9 9 0 0 0 0 13M18.5 3.5a9 9 0 0 1 0 13\"/>\
     <circle cx=\"12\" cy=\"10\" r=\"1.3\" fill=\"currentColor\"/></svg>";

/// The navigation's groups for this viewer: (heading, [(label, href, which)]).
/// A link in the navigation: its label, where it goes, and which it is.
type Link = (&'static str, String, Nav);

fn nav_groups(web: &Web, who: Option<&Login>) -> Vec<(&'static str, Vec<Link>)> {
    let station = ("Station", vec![("Station", "/station".to_string(), Nav::Station)]);
    let Some(l) = who else {
        return if *web.public_station.get() { vec![station] } else { Vec::new() };
    };
    let mut mail = vec![
        ("Areas", "/".to_string(), Nav::Areas),
        ("My mail", format!("/area/{}", seg(&l.login.to_ascii_lowercase())), Nav::MyMail),
        ("Sent", "/sent".to_string(), Nav::Sent),
        ("Search", "/search".to_string(), Nav::Search),
    ];
    if l.can_send {
        mail.push(("Send", "/post".to_string(), Nav::Send));
    }
    let mut groups = vec![("Mail", mail), station];
    groups.push(("Account", vec![("Settings", "/settings".to_string(), Nav::Settings)]));
    if l.sysop {
        groups.push((
            "Sysop",
            vec![
                ("Overview", "/sysop".to_string(), Nav::Overview),
                ("Partners", "/sysop/partners".to_string(), Nav::Partners),
                ("Sessions", "/sysop/sessions".to_string(), Nav::Sessions),
                ("Forward queue", "/sysop/queue".to_string(), Nav::Queue),
                ("Hold queue", "/sysop/held".to_string(), Nav::Held),
                ("Logs", "/sysop/logs".to_string(), Nav::Logs),
                ("Node", "/sysop/node".to_string(), Nav::Node),
                ("Users", "/sysop/users".to_string(), Nav::Users),
            ],
        ));
    }
    groups
}

fn nav_html(web: &Web, who: Option<&Login>, current: Nav) -> String {
    let mut out = String::new();
    for (heading, links) in nav_groups(web, who) {
        let _ = write!(out, "<div class=\"nav-group\"><h2>{heading}</h2>");
        for (label, href, which) in links {
            let here = if which == current { " aria-current=\"page\"" } else { "" };
            let _ = write!(out, "<a href=\"{}\"{here}>{label}</a>", esc(&href));
        }
        out.push_str("</div>");
    }
    out
}

/// Who's logged in, the theme, and logging out (or in).
fn account_html(who: Option<&Login>) -> String {
    let mut out = String::new();
    match who {
        Some(l) => {
            let _ = write!(
                out,
                "<div class=\"who\">Logged in as <strong>{}</strong></div>",
                esc(&l.login)
            );
        }
        None => out.push_str("<div class=\"who\"><a href=\"/\">Log in</a></div>"),
    }
    out.push_str(&theme_form());
    if who.is_some() {
        out.push_str(
            "<form class=\"inline-form\" method=\"post\" action=\"/logout\"><button>Log out</button></form>",
        );
    }
    out
}

/// The theme switch: three buttons posting to `/theme`, which comes back
/// to this page.
fn theme_form() -> String {
    let cx = request();
    let mut out = String::new();
    let _ = write!(
        out,
        "<form class=\"theme-form\" method=\"post\" action=\"/theme\">\
         <input type=\"hidden\" name=\"back\" value=\"{}\"><span class=\"visually-hidden\">Theme</span>",
        esc(&cx.path)
    );
    for t in [Theme::Auto, Theme::Light, Theme::Dark] {
        let pressed = if t == cx.theme { "true" } else { "false" };
        let label = match t {
            Theme::Auto => "Auto",
            Theme::Light => "Light",
            Theme::Dark => "Dark",
        };
        let _ = write!(
            out,
            "<button name=\"theme\" value=\"{}\" aria-pressed=\"{pressed}\">{label}</button>",
            t.as_str()
        );
    }
    out.push_str("</form>");
    out
}

/// The station as its pages name it: the call with its SSID, if any, so
/// that two BBSes of one call tell apart (`Q1ABC-1`, `Q1ABC-2`).
pub(crate) fn station_call(web: &Web) -> String {
    web.mailbox.station.callsign.to_string()
}

/// The whole document: the frame around `body`.
pub(crate) fn render(web: &Web, who: Option<&Login>, p: &Page<'_>, body: &str) -> Html<String> {
    let own = station_call(web);
    let theme = request().theme;
    let theme_attr = match theme {
        Theme::Auto => String::new(),
        t => format!(" data-theme=\"{}\"", t.as_str()),
    };
    let brand = format!(
        "<a class=\"brand\" href=\"/\">{MARK}<span>{} <small>BBS</small></span></a>",
        esc(&own)
    );
    let nav = nav_html(web, who, p.nav);
    let account = account_html(who);
    let mut head = String::new();
    if !p.crumbs.is_empty() {
        let _ = write!(head, "<div class=\"crumbs\">{}</div>", p.crumbs);
    }
    let _ = write!(head, "<h1>{}</h1>", esc(p.title));
    if !p.sub.is_empty() {
        let _ = write!(head, "<p class=\"sub\">{}</p>", p.sub);
    }
    let actions = if p.actions.is_empty() {
        String::new()
    } else {
        format!("<div class=\"actions\">{}</div>", p.actions)
    };
    Html(format!(
        "<!doctype html><html lang=\"en\"{theme_attr}><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"color-scheme\" content=\"light dark\">\
         <title>{title} - {own_e}</title>\
         <link rel=\"stylesheet\" href=\"/static/app.css?v={css}\">\
         <link rel=\"icon\" href=\"/static/icon.svg?v={icon}\" type=\"image/svg+xml\"><script src=\"/static/app.js?v={js}\" defer></script></head>\
         <body><div class=\"frame\">\
         <aside class=\"side\">{brand}<nav aria-label=\"Main\">{nav}</nav><div class=\"side-foot\">{account}</div></aside>\
         <header class=\"topbar\"><div class=\"topbar-row\">{brand}<details><summary>Menu</summary>\
         <div class=\"menu\">{nav}<div class=\"nav-group\">{account}</div></div></details></div></header>\
         <main class=\"content\"><div class=\"content-inner{narrow}\">\
         <div class=\"page-head\"><div>{head}</div>{actions}</div>{body}</div></main></div></body></html>",
        title = esc(p.title),
        own_e = esc(&own),
        css = *CSS_VERSION,
        js = *JS_VERSION,
        icon = *ICON_VERSION,
        narrow = if p.narrow { " narrow" } else { "" },
    ))
}

/// The login page's own frame: a card in the middle.
pub(crate) fn login(web: &Web, message: &str) -> Html<String> {
    let own = station_call(web);
    let theme_attr = match request().theme {
        Theme::Auto => String::new(),
        t => format!(" data-theme=\"{}\"", t.as_str()),
    };
    let message = if message.is_empty() {
        String::new()
    } else {
        format!("<p class=\"alert\" role=\"alert\">{}</p>", esc(message))
    };
    Html(format!(
        "<!doctype html><html lang=\"en\"{theme_attr}><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"color-scheme\" content=\"light dark\">\
         <title>Log in - {own}</title>\
         <link rel=\"stylesheet\" href=\"/static/app.css?v={css}\">\
         <link rel=\"icon\" href=\"/static/icon.svg?v={icon}\" type=\"image/svg+xml\"><script src=\"/static/app.js?v={js}\" defer></script></head>\
         <body><main class=\"login-wrap\"><div class=\"card login-card\">\
         <a class=\"brand\" href=\"/\">{MARK}<span>{own} <small>BBS</small></span></a>\
         <h1 class=\"visually-hidden\">Log in</h1>{message}\
         <form class=\"form\" method=\"post\" action=\"/login\">\
         <label class=\"field\"><span>Callsign</span><input name=\"login\" autocomplete=\"username\" \
         autocapitalize=\"characters\" spellcheck=\"false\" required autofocus></label>\
         <label class=\"field\"><span>Password</span><input name=\"password\" type=\"password\" \
         autocomplete=\"current-password\" required></label>\
         <button class=\"primary\">Log in</button></form>{station}</div>{theme}</main></body></html>",
        own = esc(&own),
        css = *CSS_VERSION,
        js = *JS_VERSION,
        icon = *ICON_VERSION,
        theme = theme_form(),
        station = if *web.public_station.get() {
            "<p class=\"login-links\"><a href=\"/station\">The station page</a></p>"
        } else {
            ""
        },
    ))
}

/// A card, with a heading and whatever goes beside it.
pub(crate) fn card(title: &str, aside: &str, body: &str) -> String {
    let aside = if aside.is_empty() {
        String::new()
    } else {
        format!("<span class=\"muted\">{aside}</span>")
    };
    format!(
        "<section class=\"card\"><header><h2>{}</h2>{aside}</header>{body}</section>",
        esc(title)
    )
}

/// A stat tile: a label, a value (HTML), and a note (HTML) under it.
pub(crate) fn tile(label: &str, value: &str, note: &str) -> String {
    let note =
        if note.is_empty() { String::new() } else { format!("<span class=\"note\">{note}</span>") };
    format!(
        "<div class=\"tile\"><span class=\"label\">{}</span><span class=\"value\">{value}</span>{note}</div>",
        esc(label)
    )
}

/// A state with its shape and word: `good`, `warning`, `serious`,
/// `critical`, `idle`, or `active`.
pub(crate) fn status(kind: &str, text: &str) -> String {
    format!("<span class=\"status {kind}\">{}</span>", esc(text))
}

pub(crate) fn badge(text: &str, class: &str) -> String {
    format!("<span class=\"badge {class}\">{}</span>", esc(text))
}

/// A button that goes somewhere (a GET form), so it looks and works as the
/// rest do. `label` is HTML (an arrow entity, say), escaped by the caller.
pub(crate) fn go(path: &str, label: &str, class: &str) -> String {
    let class = if class.is_empty() { String::new() } else { format!(" class=\"{class}\"") };
    format!("<form method=\"get\" action=\"{}\"><button{class}>{label}</button></form>", esc(path))
}

/// Page links: the first, the last, and a few around this one, with gaps
/// between. `href(n)` is page `n`'s address.
pub(crate) fn pager(page: usize, pages: usize, href: impl Fn(usize) -> String) -> String {
    if pages <= 1 {
        return String::new();
    }
    let mut out = String::from("<nav class=\"pager\" aria-label=\"Pages\">");
    if page > 1 {
        let _ = write!(out, "<a href=\"{}\" rel=\"prev\">&larr; Newer</a>", esc(&href(page - 1)));
    }
    let mut last_shown = 0;
    for n in 1..=pages {
        let near = n == 1 || n == pages || n.abs_diff(page) <= 2;
        if !near {
            continue;
        }
        if n > last_shown + 1 {
            out.push_str("<span class=\"gap\">&hellip;</span>");
        }
        if n == page {
            let _ = write!(out, "<span aria-current=\"page\">{n}</span>");
        } else {
            let _ = write!(out, "<a href=\"{}\">{n}</a>", esc(&href(n)));
        }
        last_shown = n;
    }
    if page < pages {
        let _ = write!(out, "<a href=\"{}\" rel=\"next\">Older &rarr;</a>", esc(&href(page + 1)));
    }
    out.push_str("</nav>");
    out
}

/// A time in UTC, as packet stations give it: `2026-12-29 17:57Z`.
pub(crate) fn utc(t: i64) -> String {
    jiff::Timestamp::from_second(t)
        .map(|t| t.strftime("%Y-%m-%d %H:%MZ").to_string())
        .unwrap_or_default()
}

/// How long ago `t` was, from `now`, in a word or two: `just now`, `5 min
/// ago`, `3 h ago`, `2 days ago`.
pub(crate) fn ago(t: i64, now: i64) -> String {
    let d = now - t;
    match d {
        i64::MIN..60 => "just now".into(),
        60..3600 => format!("{} min ago", d / 60),
        3600..86_400 => format!("{} h ago", d / 3600),
        86_400..172_800 => "yesterday".into(),
        _ => format!("{} days ago", d / 86_400),
    }
}

/// A `<time>` element for the UTC day `t` fell on, from `now`: `today`,
/// `yesterday`, or the date. No finer, for the page without a login.
pub(crate) fn day(t: i64, now: i64) -> String {
    let (d, today) = (t.div_euclid(86_400), now.div_euclid(86_400));
    let date = jiff::Timestamp::from_second(d * 86_400)
        .map(|t| t.strftime("%Y-%m-%d").to_string())
        .unwrap_or_default();
    let word = match today - d {
        0 => "today",
        1 => "yesterday",
        _ => &date,
    };
    format!("<time datetime=\"{date}\">{word}</time>")
}

/// When a page's live sections are as of, `now`, to the second: `Updated
/// 17:57:12Z`, and `except` what isn't live, if anything (`all but the
/// charts: reload the page for new ones`), so the time isn't taken for
/// theirs. First in the page's body, under its title (and so before the
/// first of them): it's live itself, so a refresh brings the new time with
/// the new sections, and app.js says above it when one can't be had (the
/// time being this, the server's, never the browser's).
pub(crate) fn updated(now: i64, except: Option<&str>) -> String {
    let t = jiff::Timestamp::from_second(now).unwrap_or_default();
    let except = except.map(|e| format!(", {}", esc(e))).unwrap_or_default();
    format!(
        "<p class=\"updated\" id=\"updated\" data-live=\"30\">Updated <time datetime=\"{t}\">{}</time>{except}</p>",
        t.strftime("%H:%M:%SZ"),
    )
}

/// A `<time>` element: the UTC time, with how long ago as its title.
pub(crate) fn when(t: i64, now: i64) -> String {
    let iso = jiff::Timestamp::from_second(t).map(|t| t.to_string()).unwrap_or_default();
    format!("<time datetime=\"{iso}\" title=\"{}\">{}</time>", ago(t, now), utc(t))
}

/// A count in full under ten thousand, compact above: `9,999`, `12.9K`.
pub(crate) fn count(n: i64) -> String {
    match n.unsigned_abs() {
        0..10_000 => {
            let s = n.unsigned_abs().to_string();
            let mut out = String::new();
            for (i, c) in s.chars().enumerate() {
                if i > 0 && (s.len() - i).is_multiple_of(3) {
                    out.push(',');
                }
                out.push(c);
            }
            if n < 0 { format!("-{out}") } else { out }
        }
        a if a < 1_000_000 => format!("{}{:.1}K", if n < 0 { "-" } else { "" }, a as f64 / 1000.0),
        a => format!("{}{:.1}M", if n < 0 { "-" } else { "" }, a as f64 / 1_000_000.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pager_shows_the_ends_and_the_neighborhood() {
        let p = pager(7, 20, |n| format!("/a?page={n}"));
        for n in [1, 5, 6, 8, 9, 20] {
            assert!(p.contains(&format!("href=\"/a?page={n}\">{n}</a>")), "{n}: {p}");
        }
        assert!(p.contains("<span aria-current=\"page\">7</span>"), "{p}");
        assert!(!p.contains(">2</a>") && !p.contains(">19</a>"), "{p}");
        assert_eq!(p.matches("&hellip;").count(), 2, "{p}");
        assert!(p.contains("page=6\" rel=\"prev\"") && p.contains("page=8\" rel=\"next\""), "{p}");
        assert_eq!(pager(1, 1, |n| n.to_string()), "", "one page, no pager");
        let first = pager(1, 3, |n| format!("?page={n}"));
        assert!(!first.contains("rel=\"prev\"") && first.contains("rel=\"next\""), "{first}");
        assert!(!first.contains("&hellip;"), "{first}");
    }

    #[test]
    fn counts_and_times() {
        assert_eq!(count(0), "0");
        assert_eq!(count(9_999), "9,999");
        assert_eq!(count(1_284), "1,284");
        assert_eq!(count(12_900), "12.9K");
        assert_eq!(count(4_200_000), "4.2M");
        assert_eq!(count(-1_500), "-1,500");
        assert_eq!(utc(1_798_567_020), "2026-12-29 17:57Z");
        assert_eq!(ago(100, 130), "just now");
        assert_eq!(ago(0, 300), "5 min ago");
        assert_eq!(ago(0, 3 * 3600), "3 h ago");
        assert_eq!(ago(0, 90_000), "yesterday");
        assert_eq!(ago(0, 3 * 86_400), "3 days ago");
        // By the UTC day: 1_798_502_400 is 2026-12-29 00:00Z.
        let midnight = 1_798_502_400;
        assert_eq!(day(midnight, midnight + 86_399), "<time datetime=\"2026-12-29\">today</time>");
        assert_eq!(day(midnight - 1, midnight), "<time datetime=\"2026-12-28\">yesterday</time>");
        assert_eq!(
            day(midnight - 86_401, midnight),
            "<time datetime=\"2026-12-27\">2026-12-27</time>"
        );
    }

    #[test]
    fn asset_urls_follow_their_contents() {
        assert_ne!(version("a"), version("b"));
        assert_eq!(version(CSS), *CSS_VERSION);
        assert_eq!(version(CSS).len(), 12);
    }
}
