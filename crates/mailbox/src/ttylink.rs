//! The ttylink call (JNOS's `ax25 ttycall`): in JNOS, keyboard chat with
//! the sysop at the console, when the station is attended. Ferrite has no
//! console, so a caller there leaves the sysop a message instead, filed as
//! personal mail to the station's call. Any callsign may, account or not
//! (a disabled account aside), as anyone could ring a JNOS console.

use std::io;

use ferrite_core::{Callsign, MessageType};

use crate::{Context, Post, Terminal};

/// The most a message may hold.
const MAX_BYTES: usize = 32 * 1024;

/// Takes a message from `caller` for the sysop and files it. Ends at `/EX`
/// or Ctrl-Z; a caller who just disconnects (or goes quiet past the idle
/// time) keeps what they typed.
pub async fn leave_message<T: Terminal>(
    t: &mut T,
    cx: &Context,
    caller: Callsign,
) -> io::Result<()> {
    let login = caller.without_ssid().to_string();
    let l = login.clone();
    let disabled = matches!(
        cx.store.read(move |s| s.user_by_login(&l)).await,
        Ok(Ok(Some(u))) if u.has_role("disabled")
    );
    if disabled {
        return t.write_text("Not permitted.\n").await;
    }
    let own = cx.station.callsign.base().to_string();
    t.write_text(&format!(
        "You've reached {own}'s keyboard, but the sysop isn't here. Type a message for them; \
         end it with /EX on a line of its own.\n"
    ))
    .await?;
    let mut body = String::new();
    loop {
        let line = match tokio::time::timeout(cx.idle_timeout, t.read_line()).await {
            Ok(Ok(Some(line))) => line,
            // Gone, or quiet too long: what was typed is kept.
            Ok(Ok(None)) | Err(_) => break,
            Ok(Err(e)) => return Err(e),
        };
        // `/EX` alone ends it; so does Ctrl-Z, after the text before it.
        let ctrl_z = line.trim_end().ends_with('\u{1a}');
        let text = line.trim_end().trim_end_matches('\u{1a}');
        let ex = text.trim().eq_ignore_ascii_case("/ex");
        if !ex && body.len() + text.len() < MAX_BYTES {
            body.push_str(text);
            body.push_str("\r\n");
        }
        if ex || ctrl_z {
            break;
        }
    }
    if body.trim().is_empty() {
        let _ = t.write_text("Nothing to leave. 73.\n").await;
        return Ok(());
    }
    let (rules, from, to, subject, origin) = (
        cx.post_rules(),
        login.to_ascii_lowercase(),
        own.to_ascii_lowercase(),
        format!("ttylink message from {login}"),
        format!("ttylink:{login}"),
    );
    let posted = cx
        .store
        .call(move |s| {
            rules.post(
                s,
                &Post {
                    kind: MessageType::Personal,
                    to: &to,
                    from: &from,
                    subject: &subject,
                    body: body.as_bytes(),
                    bid: None,
                    origin: &origin,
                    received_from: None,
                    raw: None,
                    received: None,
                    force_hold: None,
                    date_sent: None,
                },
            )
        })
        .await;
    match posted {
        Ok(Ok(p)) => {
            tracing::info!(
                event = "mailbox.ttylink_message_left", user = %login, message_id = p.message_id,
                "mailbox: ttylink message left for the sysop",
            );
            let _ = t.write_text("Thank you; the sysop will see it. 73.\n").await;
        }
        Ok(Err(e)) => {
            tracing::warn!(
                event = "mailbox.ttylink_message_not_stored", user = %login, error = %e,
                "mailbox: ttylink message not stored",
            );
            let _ = t.write_text("Sorry, it couldn't be saved.\n").await;
        }
        Err(_) => {
            let _ = t.write_text("Sorry, it couldn't be saved just now.\n").await;
        }
    }
    Ok(())
}
