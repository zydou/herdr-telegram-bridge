//! The daemon's single-threaded feed loop.
//!
//! One cycle every POLL_SECONDS: walk every session jsonl under
//! ~/.claude/projects — each file costs one stat through the tailer's
//! cursor, and the handful actually being written yield their new lines,
//! which render into messages and go to one worker thread per session
//! — ordered within a session (Telegram arrival order is the reading order),
//! parallel across sessions (each message's round trip is a few hundred
//! milliseconds, so a single serial sender would overrun the sweep period
//! with several active sessions).
//!
//! There is no herdr in the loop: a transcript being written IS a live
//! session, so the files themselves are the pane list — every Claude Code
//! session on the machine streams, herdr-hosted or not. What herdr used to
//! supply comes from the rows instead: the session's title (ai-title /
//! agent-name rows) and its cwd. herdr's startup hook still boots the
//! daemon, but nothing in it ever calls back.
//!
//! The cadence costs no disk: cursors live in memory, there is no state
//! file, and the only recurring writes are the per-message send logs — the
//! tail passes are page-cache reads. The config is read once at startup, so
//! a config change takes effect after `htb restart`, and a config that
//! fails to load is a startup failure (log + exit), not a state to idle in
//! — from `htb status` an idle daemon is indistinguishable from a working
//! one.
//!
//! There is no signal handler: SIGTERM kills the process, the kernel releases
//! the flock, and the in-memory cursors die with it — a restart re-attaches at
//! EOF by design. Waiting one sweep for that handover is the accepted cost.

use crate::config::{self, Config};
use crate::lock;
use crate::logging;
use crate::render::{self, Outbound, Target};
use crate::tailer::Tails;
use crate::telegram;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const POLL_SECONDS: Duration = Duration::from_secs(1);

struct Feed {
    /// Loaded once at startup; a change takes effect after `htb restart`.
    cfg: Config,
    /// The enabled agent_details categories, pre-collected from the config.
    enabled: HashSet<String>,
    tails: Tails,
    /// The latest label per session file: the ai-title/agent-name row when
    /// the transcript has one, else the newest typed prompt's leading chars.
    /// An entry exists only after the file first produced content — dead
    /// transcripts never pay the one-time backscan.
    titles: HashMap<PathBuf, String>,
    home: PathBuf,
}

pub fn run_daemon(state: &Path) -> ExitCode {
    // keep the guard alive: dropping the File would release the flock
    let _guard = match lock::acquire(state) {
        Some(f) => f,
        None => {
            logging::log("another daemon already holds the lock", &[]);
            return ExitCode::FAILURE;
        }
    };
    let cfg = match Config::load(&config::config_dir()) {
        Ok(c) => c,
        Err(e) => {
            logging::log("config error", &[("error", &e)]);
            return ExitCode::FAILURE;
        }
    };
    logging::log(
        "daemon started",
        &[("pid", &std::process::id().to_string())],
    );

    let mut feed = Feed {
        enabled: cfg.agent_details.iter().cloned().collect(),
        cfg,
        tails: Tails::default(),
        titles: HashMap::new(),
        home: std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default(),
    };
    loop {
        let started = Instant::now();
        let Some(nap) = feed.cycle() else {
            logging::log("daemon exiting — fix config.toml, then `htb ensure`", &[]);
            return ExitCode::FAILURE;
        };
        let left = nap.saturating_sub(started.elapsed());
        std::thread::sleep(left);
    }
}

impl Feed {
    /// One cycle; Some(how long to sleep). None is fatal — only the send
    /// path can ask for it now (the config was settled at startup).
    fn cycle(&mut self) -> Option<Duration> {
        if !self.cfg.usable() {
            return Some(POLL_SECONDS);
        }
        let cfg = &self.cfg;
        let enabled = &self.enabled;

        let home = self.home.to_string_lossy().into_owned();
        let projects = self.home.join(".claude").join("projects");
        let mut by_session: HashMap<String, Vec<Outbound>> = HashMap::new();

        for store in fs::read_dir(&projects).into_iter().flatten().flatten() {
            for entry in fs::read_dir(store.path()).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|e| e != "jsonl") {
                    continue;
                }
                let Some(chunk) = self.tails.drain(&path) else {
                    continue;
                };
                if chunk.is_empty() {
                    continue; // a lone newline: consumed, nothing to say
                }

                let (in_chunk_title, cwd, in_chunk_user) = render::chunk_meta(&chunk);
                // a title row in this chunk wins; otherwise the newest typed
                // prompt stands in (headless transcripts never write title
                // rows); otherwise a one-time backward scan of the file's
                // tail — the rows written before the daemon attached sit
                // behind the EOF cursor. The empty result is remembered too,
                // so the backscan happens once per file, not once per chunk.
                let remembered = self.titles.entry(path.clone()).or_default();
                let title =
                    match in_chunk_title.or(in_chunk_user.map(|u| render::fallback_title(&u))) {
                        Some(t) => {
                            *remembered = t.clone();
                            t
                        }
                        None => {
                            if remembered.is_empty() {
                                *remembered = render::backscan_title(&path).unwrap_or_default();
                            }
                            remembered.clone()
                        }
                    };
                let cwd = cwd.unwrap_or_default();
                let Some(session) = path.file_stem().map(|s| s.to_string_lossy().into_owned())
                else {
                    continue;
                };
                let target = Target {
                    session: session.clone(),
                    title,
                    folder: render::shorten_home(&cwd, &home),
                };
                let msgs = render::render_chunk(&chunk, cfg, &target, &cwd, enabled);
                by_session.entry(session).or_default().extend(msgs);
            }
        }

        if !by_session.is_empty() {
            let chat = cfg.chat_id.clone();
            std::thread::scope(|s| {
                for msgs in by_session.values() {
                    let cfg = &cfg;
                    let chat = &chat;
                    s.spawn(move || {
                        for m in msgs {
                            send_outbound(cfg, chat, m);
                        }
                    });
                }
            });
        }
        Some(POLL_SECONDS)
    }
}

/// Send one message: rich first, plain on rejection — the caller's own
/// fallback is the one retry that is safe against double-posting.
fn send_outbound(cfg: &Config, chat: &str, m: &Outbound) {
    let foot_html = m.footer.replace('\n', "<br/>"); // raw newlines collapse inside an HTML block
    let rich = format!("{}\n\n<footer>{foot_html}</footer>", m.body);
    if telegram::send_rich(cfg, chat, &rich, Some(&m.target), "sweep").is_err() {
        let plain = format!("{}\n\n{}", m.body, m.footer);
        let _ = telegram::send_text(cfg, chat, &plain, Some(&m.target), "sweep");
    }
}
