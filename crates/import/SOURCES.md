# Sources: ferrite-import

This crate is written clean-room. See the clean-room rules in `CLAUDE.md`. JNOS
file formats are described from the files themselves, as found in the author's own
JNOS 2.0 installation (snapshot of 2026-12-20). They were never taken from JNOS
source code.

| Item | Source | Notes |
|---|---|---|
| Area files (`mail/<area>.txt`) | Observed files | mbox-style `From sender ctime-date` separators. RFC 822 headers. CRLF line endings. Mixed 8-bit encodings. A separator follows a blank line or the start of the file. |
| JNOS headers `X-BBS-Msg-Type`, `X-BBS-Hold`, `X-Forwarded-To`, `X-JNOS-User-Port` | Observed files | Only `Age` was seen as a hold reason. Other values are kept as `other` with the original text. |
| BID in `Message-Id: <BID@host.bbs>` | Observed files | 1,126 of 1,127 messages. An internet Message-Id (non-`.bbs` host) carries no BID. |
| `.inf` files | Observed files | All empty in the snapshot. Non-empty ones are reported, not interpreted. |
| `.ind`, `.usr` files in `mail/` | The station's JNOS binary in the test network (2026-12-23) | An area's index and a user's read state, beside the `.txt` files; not in the station's snapshot. Not mail: the drain report skips them, and treats any other file or a subdirectory there as a gap. |
| `areas` | Observed file | `name description` lines, plus `-` separator and `#` comment lines. |
| `history` | Observed file | `BID epoch-seconds` per line. |
| `users.dat` | Observed file | Login, last login (epoch seconds), flags, then `-n` name, `-h` home BBS, `-e` email, and a trailing token. Only those named fields are interpreted. The full line is kept verbatim. No read pointers were found in it. |
| `wp/wpages`, `wp/wpagebbs` | Observed files | `call@bbs epoch` (one entry used `%` instead of `@`), and `HIERARCHY epoch`. `wpages` doesn't say which entries a user registered and which JNOS guessed from mail, so its entries import as guesses (`jnos:wpages`): a `/U` update replaces them. |
| Dates | RFC 2822 sections 3.3 and 4.3 (obsolete syntax: two-digit years, zone names) | |
| mbox | Common mbox convention | No escaping of `>From` lines was observed or assumed. |
| SMTP queue (`spool/mqueue`) | The station's JNOS binary, run in the isolated test network (2026-12-23), as a black box | `NNN.wrk`: the host it goes to, the envelope sender, then one recipient a line (a bare name is a local user, qualified with the station's host when sent). `NNN.txt`: the message. `sequence.seq`: the counter. A job is tried at once when queued. Once any recipient is accepted the job is deleted: a recipient deferred (450) in that session wasn't kept or bounced, and the log names only the first recipient. Lock files weren't seen; the report treats any other file as unknown. The station's own snapshot had no `mqueue` to compare with. |
| `forward.bbs` (for the drain report) | Observed file | Blocks between `---` lines: the partner's call (and hours), a connect line when it has more than one word, then area names. Every message in the station's forwarded areas carried an `X-Forwarded-To` mark for the partner. |
| BIDs of mail entered at JNOS | The station's JNOS binary, as above | Its `Message-Id` is `<number@host>`. The BID it was forwarded under (`E_Q2XYZ`, `P_Q2XYZ` in the test network) isn't in the message, `history`, or any other file, and the ones seen didn't match the numbers in base 36. |
