//! WebSocket surface (`/ws`): supports Hyperliquid's `l2` channel (initial
//! snapshot followed by incremental `WsL2Diff` updates) and application-level
//! `ping`/`pong`.

use std::collections::HashMap;

use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{actor::Actor, wire::Info};

pub async fn ws(ws: WebSocketUpgrade, State(actor): State<Actor>) -> Response {
    ws.on_upgrade(move |socket| serve(socket, actor))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
struct L2Sub {
    c: String,
    #[serde(default)]
    s: Option<u8>,
    #[serde(default)]
    m: Option<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "method", rename_all = "camelCase")]
enum ClientMessage {
    Ping,
    Subscribe { subscription: Subscription },
    Unsubscribe { subscription: Subscription },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum Subscription {
    #[serde(rename = "l2")]
    L2(L2Sub),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct BookSnapshot {
    coin: String,
    time: u64,
    levels: [Vec<BookLevel>; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spread: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct BookLevel {
    px: String,
    sz: String,
    n: u64,
}

#[derive(Debug, Serialize)]
struct L2Diff {
    c: String,
    t: u64,
    l: [Vec<LevelUpdate>; 2],
    r: [Vec<usize>; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    s: Option<String>,
}

#[derive(Debug, Serialize)]
struct LevelUpdate {
    p: String,
    s: String,
}

async fn serve(mut socket: WebSocket, actor: Actor) {
    let mut updates = actor.subscribe_book_updates();
    let mut subs: Vec<(L2Sub, BookSnapshot)> = Vec::new();

    loop {
        tokio::select! {
            changed = updates.changed() => {
                if changed.is_err() {
                    return;
                }
                for (sub, prev) in &mut subs {
                    let Ok(next) = fetch_book(&actor, sub).await else {
                        continue;
                    };
                    if let Some(diff) = diff_books(prev, &next) {
                        let frame = json!({
                            "channel": "l2",
                            "data": { "u": diff },
                        });
                        if socket.send(Message::Text(frame.to_string().into())).await.is_err() {
                            return;
                        }
                        *prev = next;
                    }
                }
            }
            incoming = socket.recv() => {
                let Some(Ok(msg)) = incoming else {
                    return;
                };
                match msg {
                    Message::Text(text) => {
                        if !handle_client_text(&text, &actor, &mut subs, &mut socket).await {
                            return;
                        }
                    }
                    Message::Ping(payload) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            return;
                        }
                    }
                    Message::Close(_) => return,
                    Message::Binary(_) | Message::Pong(_) => {}
                }
            }
        }
    }
}

async fn handle_client_text(
    text: &str,
    actor: &Actor,
    subs: &mut Vec<(L2Sub, BookSnapshot)>,
    socket: &mut WebSocket,
) -> bool {
    let msg: ClientMessage = match serde_json::from_str(text) {
        Ok(msg) => msg,
        Err(error) => {
            return send_json(
                socket,
                &json!({ "channel": "error", "data": format!("Invalid request: {error}") }),
            )
            .await;
        }
    };
    match msg {
        ClientMessage::Ping => send_json(socket, &json!({ "channel": "pong" })).await,
        ClientMessage::Subscribe {
            subscription: Subscription::L2(sub),
        } => {
            let book = match fetch_book(actor, &sub).await {
                Ok(book) => book,
                Err(error) => {
                    return send_json(socket, &json!({ "channel": "error", "data": error })).await;
                }
            };
            let ack = json!({
                "channel": "subscriptionResponse",
                "data": {
                    "method": "subscribe",
                    "subscription": {
                        "type": "l2",
                        "c": sub.c,
                        "s": sub.s,
                        "m": sub.m,
                    }
                }
            });
            if !send_json(socket, &ack).await {
                return false;
            }
            let snap = json!({
                "channel": "l2",
                "data": { "s": book },
            });
            if !send_json(socket, &snap).await {
                return false;
            }
            if let Some((_, existing)) = subs.iter_mut().find(|(s, _)| s == &sub) {
                *existing = book;
            } else {
                subs.push((sub, book));
            }
            true
        }
        ClientMessage::Unsubscribe {
            subscription: Subscription::L2(sub),
        } => {
            subs.retain(|(s, _)| s != &sub);
            let ack = json!({
                "channel": "subscriptionResponse",
                "data": {
                    "method": "unsubscribe",
                    "subscription": {
                        "type": "l2",
                        "c": sub.c,
                        "s": sub.s,
                        "m": sub.m,
                    }
                }
            });
            send_json(socket, &ack).await
        }
    }
}

async fn send_json(socket: &mut WebSocket, value: &Value) -> bool {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .is_ok()
}

async fn fetch_book(actor: &Actor, sub: &L2Sub) -> Result<BookSnapshot, String> {
    let bytes = actor
        .info_bytes(Info::L2Book {
            coin: sub.c.clone(),
            n_sig_figs: sub.s,
            mantissa: sub.m,
        })
        .await?;
    serde_json::from_slice(&bytes).map_err(|err| format!("invalid book JSON: {err}"))
}

fn diff_books(prev: &BookSnapshot, next: &BookSnapshot) -> Option<L2Diff> {
    if prev.levels == next.levels {
        return None;
    }
    let mut updates: [Vec<LevelUpdate>; 2] = [Vec::new(), Vec::new()];
    let mut removals: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    for side in 0..2 {
        let prev_map: HashMap<&str, &str> = prev.levels[side]
            .iter()
            .map(|lvl| (lvl.px.as_str(), lvl.sz.as_str()))
            .collect();
        let next_map: HashMap<&str, &str> = next.levels[side]
            .iter()
            .map(|lvl| (lvl.px.as_str(), lvl.sz.as_str()))
            .collect();
        // Descending index order matches Hyperliquid's wire format.
        for (idx, lvl) in prev.levels[side].iter().enumerate().rev() {
            if !next_map.contains_key(lvl.px.as_str()) {
                removals[side].push(idx);
            }
        }
        for lvl in &next.levels[side] {
            if prev_map.get(lvl.px.as_str()).copied() != Some(lvl.sz.as_str()) {
                updates[side].push(LevelUpdate {
                    p: lvl.px.clone(),
                    s: lvl.sz.clone(),
                });
            }
        }
    }
    Some(L2Diff {
        c: next.coin.clone(),
        t: next.time,
        l: updates,
        r: removals,
        s: next.spread.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(bids: &[(&str, &str)], asks: &[(&str, &str)]) -> BookSnapshot {
        BookSnapshot {
            coin: "@142".to_owned(),
            time: 100,
            levels: [
                bids.iter()
                    .map(|(px, sz)| BookLevel {
                        px: (*px).to_owned(),
                        sz: (*sz).to_owned(),
                        n: 1,
                    })
                    .collect(),
                asks.iter()
                    .map(|(px, sz)| BookLevel {
                        px: (*px).to_owned(),
                        sz: (*sz).to_owned(),
                        n: 1,
                    })
                    .collect(),
            ],
            spread: None,
        }
    }

    #[test]
    fn diff_books_emits_exact_removals_and_level_updates() {
        let prev = snap(
            &[("48020", "1"), ("48019", "2"), ("48018", "3")],
            &[("48021", "4")],
        );
        assert!(diff_books(&prev, &prev).is_none());

        let next = snap(&[("48020", "1.5"), ("48018", "3"), ("48017", "5")], &[]);
        let diff = diff_books(&prev, &next).unwrap();
        assert_eq!(diff.r[0], vec![1]);
        assert_eq!(diff.r[1], vec![0]);
        assert_eq!(diff.l[0].len(), 2);
        assert_eq!(diff.l[0][0].p, "48020");
        assert_eq!(diff.l[0][0].s, "1.5");
        assert_eq!(diff.l[0][1].p, "48017");
        assert_eq!(diff.l[0][1].s, "5");
        assert!(diff.l[1].is_empty());

        // Emptying the entire book removes all indices in descending order.
        let empty = snap(&[], &[]);
        let cleared = diff_books(&next, &empty).unwrap();
        assert_eq!(cleared.r[0], vec![2, 1, 0]);
        assert!(cleared.r[1].is_empty());
        assert!(cleared.l[0].is_empty());
        assert!(cleared.l[1].is_empty());

        // Populating an empty book has no removals and emits all levels.
        let repopulated = diff_books(&empty, &prev).unwrap();
        assert!(repopulated.r[0].is_empty());
        assert!(repopulated.r[1].is_empty());
        assert_eq!(repopulated.l[0].len(), 3);
        assert_eq!(repopulated.l[1].len(), 1);
    }
}
