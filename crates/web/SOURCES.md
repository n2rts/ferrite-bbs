# Sources: ferrite-web

This crate is written clean-room. See the clean-room rules in `CLAUDE.md`.

| Item | Source |
|---|---|
| HTTP | Provided by `axum`/`hyper` (MIT) |
| Session cookie attributes (`HttpOnly`, `SameSite=Strict`, `Max-Age`) | RFC 6265, and the SameSite cookie specification draft |
| HTML escaping of every displayed value | OWASP XSS prevention guidance |
| Finger server (in the daemon) | RFC 1288; forwarding refused per its security section |
| HTTPS | rustls through `ferrite-tls`; handshakes in their own tasks |
| Atom feeds | RFC 4287; entry and feed ids are `tag:` URIs (RFC 4151) |
| HTTP Basic authentication for feeds | RFC 7617 |
| Content-Security-Policy on every response (no inline styles or scripts; forms and frames limited) | W3C Content Security Policy Level 3 |
| `X-Content-Type-Options: nosniff` | WHATWG Fetch Standard |
| `Referrer-Policy: same-origin` | W3C Referrer Policy |
| `X-Frame-Options: DENY` | RFC 7034 |
| Light and dark themes (`prefers-color-scheme`, `color-scheme`) | W3C Media Queries Level 5; CSS Color Adjustment Module Level 1 |
| Text contrast of every ink and link color (4.5:1 at least, both themes) | WCAG 2.2, success criterion 1.4.3; checked with the WCAG relative-luminance formula |
| Chart and status colors: a validated eight-slot categorical set, a one-hue sequential ramp, and status colors, each with a light and a dark step | The dataviz method's reference palette, run through its validator against this stylesheet's surfaces (light: all checks pass, three slots under 3:1 on the surface, so every chart has a table; dark: all pass) |
| The current page in the navigation (`aria-current`), the menu on narrow screens (`<details>`) | WAI-ARIA 1.2; HTML Living Standard |
| Fonts: the viewer's own system fonts (`system-ui`, `ui-monospace`), nothing downloaded | CSS Fonts Module Level 4 |
| Charts: the form for each job (columns over time, lines to compare two series, ranked bars, a heatmap for hour by weekday, sparklines, meters, a segmented bar), bars 24 px at most with 4 px rounded data ends, 2 px lines, a 2 px surface gap between stacked parts, hairline grid lines, one axis, a legend for two or more series, a table with every value beside each chart, tooltips that never gate a value, a missing reading drawn as a gap and said as "no sample", never as zero | The dataviz method's form heuristic, mark specs, and anti-patterns |
| Accessible charts (`role="img"`, a `<title>` and `<desc>` named by `aria-labelledby`, a `<title>` on each mark) | SVG 2; WAI-ARIA 1.2 |
| The script (`static/app.js`): tooltips that enhance and never gate (every value is in each chart's table), shown on keyboard focus too, built with `textContent`; sections refreshed from the server's own escaped HTML (`DOMParser`), not while the tab is hidden, a refresh given up after 25 seconds (`AbortController`), a failed one said in a `role="status"` notice, a redirected one (signed out) answered by loading the page again; the theme set with `fetch` | The dataviz method's interaction rules; HTML Living Standard; WHATWG Fetch Standard; WHATWG DOM Standard (aborting); WAI-ARIA 1.2 (`status`) |
