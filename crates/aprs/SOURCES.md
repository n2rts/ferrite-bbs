# Sources: ferrite-aprs

This crate is written clean-room. See the clean-room rules in `CLAUDE.md`.

| Item | Source |
|---|---|
| Position report `!DDMM.mmN/DDDMM.mmW` + symbol, status report `>` | APRS Protocol Reference 1.0.1, chapters 6, 8, 16 |
| Position ambiguity (blanking trailing digits) | APRS Protocol Reference 1.0.1, chapter 6 |
| Login line `user CALL pass N vers NAME VER filter F`, `# logresp`, `TCPIP*` path | APRS-IS documentation (aprs-is.net) |
| Tocall `APZFER` | APZxxx is the experimental-software range in the APRS tocall registry |
| A quiet connection: servers send a `#` comment when the connection has been quiet, so 120 s with nothing at all means it's dead; the client sends `# ferrite-bbs keepalive` after 240 s of saying nothing | javAPRSSrvr User's Guide (aprs-is.net): `KeepAliveInterval` 20 s by default, the quiet time before a keepalive goes to a client; aprs-is.net, "Connecting to APRS-IS": servers "periodically send lines beginning with a #", and "Lines starting with # are considered comments and ignored". aprsc's own interval is **unverified** (reported as 20 s). The 120 s and 240 s are our choices. Prompted 2026-12-27: connections reset 20 or 30 minutes after login, found only at the next beacon. |
| Messages to this station's call: `:ADDRESSEE:text{id` (addressee padded to nine), acknowledged `:SENDER:ackid`, each copy; without an id, not acknowledged; an `ack`/`rej` received is ignored | APRS Protocol Reference 1.0.1, chapter 14. **Checked** against the spec (local copy, 2026-12-27). The reply-ack form `{id}ack` (from APRS 1.1) is read for its id only |
| A message is acknowledged only once it's stored: a repeat while storing is ignored, one after is acknowledged again, one after a failed store (or a full inbox) is tried again; numbered messages are known by sender and id, others by sender and text, for two hours (five minutes while being stored), not across a restart | Our design, from chapter 14's rule that a sender repeats a numbered message until it hears the ack (so an ack must stand for a stored message). After a restart, a message whose ack was lost may be filed twice; it isn't lost |
| Directed queries: `?APRST`/`?PING?` (a route trace), `?APRSP` (position), `?APRSS` (status); others ignored; queries and replies carry no id | APRS Protocol Reference 1.0.1, chapter 15. The trace reply's text is the query's header as it arrived (`SRC>DEST,PATH`): the spec's own example is unclear about whose header it is. One reply per sender per 30 s is our choice |
| `g/CALL` added to the login filter, so messages to the station's call pass a range filter | aprs-is.net, "Server-side Filter Commands": the group message filter "passes all message packets with the specified addressee"; filters are separated by spaces, and a packet passes if any matches. **Checked** 2026-12-27 |
