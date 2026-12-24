//! Play a Jellyfin title in another app on this TV.
//!
//! Litefin takes the title as a launch parameter. The other clients do not:
//! Luma opens them, waits for their session on the server and uses Jellyfin's
//! own remote control. That must never reach another TV of the same user, and
//! never replace something the user started meanwhile.
use super::*;

const LITEFIN: &str = "org.litefin.app";
/// Clients that accept a title in one of the two ways.
const CLIENTS: [&str; 4] = [
    "org.jellyfin.webos",
    LITEFIN,
    "org.moonfin.webos",
    "nl.timsas.jellyfin.multiuser",
];

/// The clients on this TV, in the order of `CLIENTS`.
pub fn clients(apps: &[crate::model::App]) -> Vec<&crate::model::App> {
    CLIENTS
        .iter()
        .filter_map(|id| apps.iter().find(|app| app.id == *id))
        .collect()
}

/// The app that Play opens.
pub struct Player {
    pub id: String,
    pub title: String,
    pub attempt: u64,
}

static ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Taken when Play is pressed, not when the worker starts: coming back to Luma
/// then also cancels a request that still waits in the queue.
pub fn begin() -> u64 {
    ATTEMPT.fetch_add(1, Ordering::SeqCst) + 1
}

/// Back in Luma: do not start anything in the other app any more.
pub fn stop() {
    ATTEMPT.fetch_add(1, Ordering::SeqCst);
}

fn current(attempt: u64) -> bool {
    ATTEMPT.load(Ordering::SeqCst) == attempt
}

struct Timing {
    /// A cold start of a web app takes several seconds.
    wait: Duration,
    /// From the first sight of the session to the command: the app loads its Home.
    settle: Duration,
    /// Sent once more when nothing at all plays by then.
    retry: Duration,
    poll: Duration,
}
const TIMING: Timing = Timing {
    wait: Duration::from_secs(45),
    settle: Duration::from_secs(2),
    retry: Duration::from_secs(12),
    poll: Duration::from_secs(1),
};
const TRIES: u32 = 2;
/// Coming back sooner than this is a change of mind, not a failure to explain.
const PATIENCE: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq)]
enum Outcome {
    Playing,
    /// The user started something else in the app.
    Interrupted,
    /// Back in Luma after this time.
    Cancelled(Duration),
    NotConnected,
    /// More than one session could be this TV.
    Ambiguous,
    /// HTTP status, or none without an answer.
    Refused(Option<u16>),
    Ignored,
}

impl Outcome {
    /// What to tell the user, when there is something to tell.
    fn message(&self, app: &str, user: &str) -> Option<String> {
        match self {
            Self::Playing | Self::Interrupted => None,
            Self::Cancelled(after) if *after < PATIENCE => None,
            Self::Cancelled(_) | Self::Ignored => Some(format!("{app} did not start the title")),
            Self::NotConnected => Some(format!(
                "{app} did not connect to the server. Sign in there as {user}"
            )),
            Self::Ambiguous => Some(format!(
                "Luma cannot tell which {app} is on this TV. Start the title there"
            )),
            Self::Refused(Some(status)) => Some(format!(
                "The server did not let Luma start the title in {app} ({status})"
            )),
            Self::Refused(None) => Some("The Jellyfin server did not answer".into()),
        }
    }
}

/// What identifies this TV among the sessions of the user.
struct Tv {
    address: Option<String>,
    /// Sessions that were connected before the app was opened.
    before: Vec<String>,
}

enum Found<'a> {
    None,
    One(&'a Value),
    Several,
}

fn sessions(agent: &ureq::Agent, link: &JellyfinLink) -> Vec<Value> {
    get(agent, link, "/Sessions")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn controllable(s: &Value) -> bool {
    s.get("SupportsRemoteControl").and_then(Value::as_bool) == Some(true)
}

fn address(s: &Value) -> String {
    let address = text(s, "RemoteEndPoint");
    address
        .strip_prefix("::ffff:")
        .map_or(address.clone(), str::to_owned)
}

fn playing(s: &Value) -> String {
    s.get("NowPlayingItem")
        .map_or(String::new(), |item| text(item, "Id"))
}

/// The session of the opened app on this TV. Another TV with the same user and
/// app looks the same except for its address, so the address must be proven.
fn find<'a>(all: &'a [Value], link: &JellyfinLink, app: &str, tv: &Tv) -> Found<'a> {
    // The address the server sees for Luma. It differs from the TV's own behind
    // a proxy, where every device can have it: then only a new session counts.
    let luma = all
        .iter()
        .find(|s| text(s, "DeviceId") == link.device_id)
        .map(address)
        .filter(|a| !a.is_empty());
    let here = |s: &Value| {
        let address = Some(address(s)).filter(|a| !a.is_empty());
        address.is_some()
            && (address == tv.address
                || luma != tv.address && address == luma && !tv.before.contains(&text(s, "Id")))
    };
    let app = app.to_lowercase();
    let mut named = vec![];
    let mut other = vec![];
    for s in all {
        if !controllable(s)
            || text(s, "UserId") != link.user_id
            || text(s, "DeviceId") == link.device_id
            || !here(s)
        {
            continue;
        }
        let client = text(s, "Client").to_lowercase();
        let webos = client.contains("webos");
        // "Jellyfin" alone would also match a browser on this address.
        if client.contains(&app) && (webos || !app.contains("jellyfin")) {
            named.push(s);
        } else if webos {
            other.push(s);
        }
    }
    let matches = if named.is_empty() { other } else { named };
    match matches[..] {
        [] => Found::None,
        [one] => Found::One(one),
        _ => Found::Several,
    }
}

/// Parameters for a client that opens a title by itself. Litefin plays it from
/// the saved position, with its own subtitle settings.
fn launch_params(app: &str, item: &str) -> Option<Value> {
    (app == LITEFIN).then(|| json!({"itemId": item, "play": true}))
}

pub(super) fn play(
    reply: &mpsc::Sender<Response>,
    link: &JellyfinLink,
    request: PlayRequest,
    app: &Player,
) {
    let agent = agent();
    let Some(guid) = item_of(request.id) else {
        let _ = reply.send(Response::Failed("Open the title again".into()));
        return;
    };
    // Before the app opens: an error is still visible in Luma.
    let chosen = match choose(&agent, link, &guid, &request) {
        Ok(chosen) => chosen,
        Err(why) => {
            let _ = reply.send(Response::Failed(why.to_owned()));
            return;
        }
    };
    let target = chosen.target();
    let id = text(target, "Id");
    let params = launch_params(&app.id, &id);
    let direct = params.is_some();
    let tv = Tv {
        address: local_ipv4().map(|ip| ip.to_string()),
        before: if direct {
            vec![]
        } else {
            sessions(&agent, link)
                .iter()
                .filter(|s| controllable(s))
                .map(|s| text(s, "Id"))
                .collect()
        },
    };
    if !current(app.attempt) {
        return;
    }
    log(&format!(
        "open {} {}",
        app.id,
        if direct { "with the title" } else { "remote" }
    ));
    let _ = reply.send(Response::OpenApp {
        app: app.id.clone(),
        params,
        card: request.id,
    });
    if direct {
        return;
    }
    let ticks = target
        .get("UserData")
        .and_then(|d| d.get("PlaybackPositionTicks"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut query = format!("playCommand=PlayNow&itemIds={id}&startPositionTicks={ticks}");
    // Without a choice on the title card, the app uses its own subtitle settings.
    if let Some(want) = &request.subtitle {
        query.push_str(&subtitle_query(&agent, link, &id, want));
    }
    let outcome = start(&agent, link, app, &tv, &id, &query, &TIMING);
    log(&format!("result {outcome:?}"));
    if let Some(message) = outcome.message(&app.title, &link.user_name) {
        let _ = reply.send(Response::NotStarted(message));
    }
}

fn subtitle_query(agent: &ureq::Agent, link: &JellyfinLink, id: &str, want: &str) -> String {
    get(agent, link, &format!("/Items/{id}?userId={}", link.user_id))
        .and_then(|item| item.get("MediaSources")?.as_array()?.first().cloned())
        .and_then(|source| {
            let index = streams(&source, "Subtitle")
                .iter()
                .find(|s| stream_label(s) == want)?
                .get("Index")?
                .as_i64()?;
            Some(format!(
                "&mediaSourceId={}&subtitleStreamIndex={index}",
                text(&source, "Id")
            ))
        })
        .unwrap_or_default()
}

fn start(
    agent: &ureq::Agent,
    link: &JellyfinLink,
    app: &Player,
    tv: &Tv,
    id: &str,
    query: &str,
    timing: &Timing,
) -> Outcome {
    let started = Instant::now();
    // When the session was first seen, and what it played then.
    let mut seen: Option<(Instant, String)> = None;
    let mut sent: Option<Instant> = None;
    let mut tries = 0;
    let mut last = String::new();
    loop {
        if !current(app.attempt) {
            return Outcome::Cancelled(started.elapsed());
        }
        if started.elapsed() >= timing.wait {
            return if sent.is_some() {
                Outcome::Ignored
            } else {
                Outcome::NotConnected
            };
        }
        let all = sessions(agent, link);
        let summary = summary(&all, link, tv);
        if summary != last {
            log(&summary);
            last = summary;
        }
        match find(&all, link, &app.title, tv) {
            Found::None => {}
            Found::Several => return Outcome::Ambiguous,
            Found::One(session) => {
                let now = playing(session);
                if now == id {
                    return Outcome::Playing;
                }
                let (since, first) = seen.get_or_insert_with(|| (Instant::now(), now.clone()));
                if !now.is_empty() && now != *first {
                    return Outcome::Interrupted;
                }
                let ready = match sent {
                    None => since.elapsed() >= timing.settle,
                    Some(at) if at.elapsed() < timing.retry => false,
                    Some(_) if tries >= TRIES => return Outcome::Ignored,
                    // Only into silence: anything that plays is the user's.
                    Some(_) => now.is_empty(),
                };
                if ready && current(app.attempt) {
                    let status = agent
                        .post(&format!(
                            "{}/Sessions/{}/Playing?{query}",
                            link.server,
                            text(session, "Id")
                        ))
                        .header("Authorization", &auth(&link.device_id, &link.token))
                        .send_empty()
                        .ok()
                        .map(|r| r.status().as_u16());
                    log(&format!("command {} status={status:?}", tries + 1));
                    if !status.is_some_and(|s| (200..300).contains(&s)) {
                        return Outcome::Refused(status);
                    }
                    sent = Some(Instant::now());
                    tries += 1;
                }
            }
        }
        thread::sleep(timing.poll);
    }
}

/// For the log: which apps the server shows, without ids, names or addresses.
fn summary(all: &[Value], link: &JellyfinLink, tv: &Tv) -> String {
    let list: Vec<String> = all
        .iter()
        .filter(|s| text(s, "UserId") == link.user_id)
        .map(|s| {
            format!(
                "{}[remote={} here={} playing={}]",
                text(s, "Client"),
                controllable(s),
                Some(address(s)) == tv.address,
                !playing(s).is_empty()
            )
        })
        .collect();
    format!("sessions {}", list.join(" "))
}

/// Never tokens, ids, addresses or titles.
fn log(message: &str) {
    use std::io::Write;
    let root = Path::new("/media/developer/com.denisefremov.luma");
    if cfg!(test) || !root.exists() {
        return;
    }
    let path = root.join("luma-jellyfin.log");
    let full = std::fs::metadata(&path).is_ok_and(|m| m.len() > 64 * 1024);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!full)
        .truncate(full)
        .open(path);
    if let Ok(mut file) = file {
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let _ = writeln!(file, "{time} {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::server;
    use super::*;
    use std::sync::Arc;

    /// `ATTEMPT` is one per process, as in the app.
    static SERIAL: Mutex<()> = Mutex::new(());
    const HERE: &str = "10.0.0.30";
    const QUICK: Timing = Timing {
        wait: Duration::from_millis(900),
        settle: Duration::from_millis(30),
        retry: Duration::from_millis(80),
        poll: Duration::from_millis(10),
    };

    fn session(id: &str, client: &str, address: &str) -> Value {
        json!({"Id": id, "Client": client, "UserId": "me", "DeviceId": format!("d-{id}"),
            "RemoteEndPoint": address, "SupportsRemoteControl": true})
    }
    fn luma(address: &str) -> Value {
        json!({"Id": "0", "Client": "Luma", "UserId": "me", "DeviceId": "luma",
            "RemoteEndPoint": address})
    }
    fn tv(before: &[&str]) -> Tv {
        Tv {
            address: Some(HERE.into()),
            before: before.iter().map(|s| s.to_string()).collect(),
        }
    }
    fn player(id: &str, title: &str) -> Player {
        Player {
            id: id.into(),
            title: title.into(),
            attempt: begin(),
        }
    }
    fn pick(all: &[Value], app: &str, tv: &Tv) -> String {
        let link = JellyfinLink {
            user_id: "me".into(),
            device_id: "luma".into(),
            ..Default::default()
        };
        match find(all, &link, app, tv) {
            Found::None => "none".into(),
            Found::One(s) => text(s, "Id"),
            Found::Several => "several".into(),
        }
    }

    #[test]
    fn only_the_app_on_this_tv_is_found() {
        let mut other_user = session("5", "Jellyfin for WebOS", HERE);
        other_user["UserId"] = json!("someone");
        let mut closed = session("6", "Jellyfin for WebOS", HERE);
        closed["SupportsRemoteControl"] = json!(false);
        let mut all = vec![
            luma(HERE),
            session("1", "Jellyfin Web", HERE),
            session("2", "Jellyfin iOS", "10.0.0.14"),
            other_user,
            closed,
            // The bedroom TV: same user, same app, connected first or later.
            session("3", "Jellyfin for WebOS", "10.0.0.31"),
        ];
        assert_eq!(pick(&all, "Jellyfin", &tv(&[])), "none");
        assert_eq!(pick(&all, "Jellyfin", &tv(&["3"])), "none");
        // Also when the app was already open in the background here.
        all.push(session("4", "Jellyfin for WebOS", "::ffff:10.0.0.30"));
        assert_eq!(pick(&all, "Jellyfin", &tv(&["3", "4"])), "4");
        all.push(session("7", "Moonfin", HERE));
        assert_eq!(pick(&all, "Moonfin", &tv(&[])), "7");
        assert_eq!(pick(&all, "Jellyfin", &tv(&[])), "4");
    }

    #[test]
    fn behind_a_proxy_only_one_new_session_counts() {
        let proxy = "172.16.0.2";
        let mut all = vec![luma(proxy), session("bedroom", "Jellyfin for WebOS", proxy)];
        assert_eq!(pick(&all, "Jellyfin", &tv(&["bedroom"])), "none");
        all.push(session("here", "Jellyfin for WebOS", proxy));
        assert_eq!(pick(&all, "Jellyfin", &tv(&["bedroom"])), "here");
        all.push(session("kitchen", "Jellyfin for WebOS", proxy));
        assert_eq!(pick(&all, "Jellyfin", &tv(&["bedroom"])), "several");
    }

    /// Runs `start` against a server where `playing(commands so far)` is what
    /// the app plays, and returns the outcome with the commands it received.
    fn run(
        status: u16,
        connected: bool,
        playing: impl Fn(usize) -> &'static str + Send + 'static,
    ) -> (Outcome, usize) {
        let posts = Arc::new(Mutex::new(0));
        let count = posts.clone();
        let link = server(move |request| {
            let mut posts = count.lock().unwrap();
            if request.starts_with("POST /Sessions/tv/Playing?playCommand=PlayNow") {
                *posts += 1;
                return (status, String::new());
            }
            let mut app = session("tv", "Jellyfin for WebOS", HERE);
            app["SupportsRemoteControl"] = json!(connected);
            let item = playing(*posts);
            if !item.is_empty() {
                app["NowPlayingItem"] = json!({"Id": item});
            }
            (200, json!([luma(HERE), app]).to_string())
        });
        let app = player("org.jellyfin.webos", "Jellyfin");
        let query = "playCommand=PlayNow&itemIds=film";
        let outcome = start(&agent(), &link, &app, &tv(&[]), "film", query, &QUICK);
        let posts = *posts.lock().unwrap();
        (outcome, posts)
    }

    #[test]
    fn a_command_is_repeated_only_into_silence() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let film_after = |n| move |posts| if posts >= n { "film" } else { "" };
        assert_eq!(run(204, true, film_after(1)), (Outcome::Playing, 1));
        assert_eq!(run(204, true, film_after(2)), (Outcome::Playing, 2));
        assert_eq!(run(204, true, |_| ""), (Outcome::Ignored, 2));
        // The user started something in the app after the first command.
        let own = |posts| if posts == 0 { "" } else { "own choice" };
        assert_eq!(run(204, true, own), (Outcome::Interrupted, 1));
        // It played something from before: replaced once, never twice.
        assert_eq!(run(204, true, |_| "old").1, 1);
    }

    #[test]
    fn a_choice_made_while_the_app_settles_is_left_alone() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let looks = std::sync::atomic::AtomicU32::new(0);
        let own = move |_| {
            if looks.fetch_add(1, Ordering::SeqCst) == 0 {
                ""
            } else {
                "own choice"
            }
        };
        assert_eq!(run(204, true, own), (Outcome::Interrupted, 0));
    }

    #[test]
    fn failures_say_what_went_wrong() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let say = |o: &Outcome| o.message("Jellyfin", "ana");
        let (refused, _) = run(403, true, |_| "");
        assert_eq!(refused, Outcome::Refused(Some(403)));
        assert!(say(&refused).unwrap().contains("403"));
        let (missing, posts) = run(204, false, |_| "");
        assert_eq!((&missing, posts), (&Outcome::NotConnected, 0));
        assert!(say(&missing).unwrap().contains("Sign in there as ana"));
        assert!(say(&Outcome::Ignored).is_some() && say(&Outcome::Ambiguous).is_some());
        assert_eq!(say(&Outcome::Playing), None);
        assert_eq!(say(&Outcome::Cancelled(Duration::from_secs(2))), None);
        assert!(say(&Outcome::Cancelled(Duration::from_secs(30))).is_some());
    }

    #[test]
    fn litefin_gets_the_title_and_a_cancelled_request_opens_nothing() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let link = server(|request| {
            assert!(request.starts_with("GET /Items/"), "{request}");
            (200, json!({"Id": "film", "Type": "Movie"}).to_string())
        });
        let request = PlayRequest {
            id: card_id("film"),
            ..Default::default()
        };
        let (reply, answers) = mpsc::channel();
        play(&reply, &link, request.clone(), &player(LITEFIN, "Litefin"));
        let Ok(Response::OpenApp { app, params, card }) = answers.try_recv() else {
            panic!("Litefin was not opened");
        };
        assert_eq!((app.as_str(), card), (LITEFIN, request.id));
        assert_eq!(params, Some(json!({"itemId": "film", "play": true})));
        assert!(answers.try_recv().is_err());
        // Back in Luma while the request still waited in the queue.
        let queued = player(LITEFIN, "Litefin");
        stop();
        play(&reply, &link, request, &queued);
        assert!(answers.try_recv().is_err());
    }
}
