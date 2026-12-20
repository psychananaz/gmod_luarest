use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::http::{self, ReadError, Request};

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const BIND_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TIMEOUT_SECONDS: f64 = 600.0;
const JSON: &str = "application/json";

const SNAPSHOT: &str = r#"if not RAPI then error("the RAPI helpers are not loaded in this realm") end return RAPI.snapshot()"#;

pub type JobResult = Result<String, String>;

/// What a job printed to the console while it ran, alongside its result.
pub struct JobOutcome {
    pub result: JobResult,
    pub output: String,
}

pub struct Job {
    pub code: String,
    cancelled: Arc<AtomicBool>,
    reply: Sender<JobOutcome>,
}

impl Job {
    /// True once the request gave up waiting, so code the caller saw fail never runs later.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn reply(self, outcome: JobOutcome) {
        // The client may have disconnected while the job waited for a game tick.
        let _ = self.reply.send(outcome);
    }
}

pub enum Event {
    Log(String),
    Job(Job),
}

/// Serves the HTTP API on a background thread and queues jobs for the game's main thread.
pub struct Bridge {
    stop: Arc<AtomicBool>,
    events: Receiver<Event>,
    thread: Option<JoinHandle<()>>,
}

impl Bridge {
    pub fn start(port: u16, realm: &'static str) -> Bridge {
        let stop = Arc::new(AtomicBool::new(false));
        let (events_tx, events) = mpsc::channel();

        let thread = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                listen(
                    port,
                    &Context {
                        realm,
                        stop: &stop,
                        events: &events_tx,
                    },
                )
            })
        };

        Bridge {
            stop,
            events,
            thread: Some(thread),
        }
    }

    pub fn drain(&self) -> Vec<Event> {
        self.events.try_iter().collect()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // The thread must finish before the DLL unloads, or it would run code that is no longer mapped.
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Context<'a> {
    realm: &'static str,
    stop: &'a AtomicBool,
    events: &'a Sender<Event>,
}

impl Context<'_> {
    fn log(&self, message: String) {
        let _ = self.events.send(Event::Log(message));
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

fn sleep_unless_stopped(duration: Duration, ctx: &Context) {
    let mut slept = Duration::ZERO;
    while slept < duration && !ctx.stopping() {
        thread::sleep(POLL_INTERVAL);
        slept += POLL_INTERVAL;
    }
}

fn listen(port: u16, ctx: &Context) {
    let mut reported_bind_error = false;
    let listener = loop {
        if ctx.stopping() {
            return;
        }
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => break listener,
            Err(err) => {
                if !reported_bind_error {
                    ctx.log(format!(
                        "could not listen on 127.0.0.1:{port} ({err}), retrying"
                    ));
                    reported_bind_error = true;
                }
                sleep_unless_stopped(BIND_RETRY_INTERVAL, ctx);
            }
        }
    };

    if let Err(err) = listener.set_nonblocking(true) {
        ctx.log(format!("could not configure the listener: {err}"));
        return;
    }
    ctx.log(format!("serving http://127.0.0.1:{port}"));

    thread::scope(|scope| {
        while !ctx.stopping() {
            match listener.accept() {
                Ok((stream, _)) => {
                    scope.spawn(move || serve(stream, ctx));
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(POLL_INTERVAL)
                }
                Err(err) => {
                    ctx.log(format!("accept failed: {err}"));
                    thread::sleep(POLL_INTERVAL);
                }
            }
        }
    });
}

fn serve(mut stream: TcpStream, ctx: &Context) {
    let configured = stream
        .set_nonblocking(false)
        .and_then(|()| stream.set_read_timeout(Some(POLL_INTERVAL)));
    if configured.is_err() {
        return;
    }

    let reply =
        match http::read_request(&mut stream, ctx.stop, Instant::now() + REQUEST_READ_TIMEOUT) {
            Ok(request) => route(&request, ctx),
            Err(ReadError::Closed) => return,
            Err(ReadError::Rejected(status, message)) => Reply::error(status, message),
        };
    // A client that hung up before the answer is not worth reporting.
    let _ = http::write_response(
        &mut stream,
        reply.status,
        reply.content_type,
        reply.body.as_bytes(),
    );
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: String,
}

impl Reply {
    fn json(status: u16, value: &impl Serialize) -> Reply {
        let mut body = serde_json::to_string(value).expect("response types always serialize");
        body.push('\n');
        Reply {
            status,
            content_type: JSON,
            body,
        }
    }

    fn error(status: u16, message: &str) -> Reply {
        #[derive(Serialize)]
        struct Error<'a> {
            error: &'a str,
        }
        Reply::json(status, &Error { error: message })
    }

    /// A Lua error becomes `lua_error_status`, since only `/lua` treats it as an expected answer.
    fn lua(outcome: &JobOutcome, lua_error_status: u16) -> Reply {
        #[derive(Serialize)]
        struct Lua<'a> {
            ok: bool,
            result: &'a str,
            #[serde(skip_serializing_if = "str::is_empty")]
            output: &'a str,
        }
        let (status, ok, result) = match &outcome.result {
            Ok(result) => (200, true, result),
            Err(error) => (lua_error_status, false, error),
        };
        Reply::json(
            status,
            &Lua {
                ok,
                result,
                output: &outcome.output,
            },
        )
    }
}

fn route(request: &Request, ctx: &Context) -> Reply {
    let timeout = match request.param("timeout").map(parse_timeout) {
        None => DEFAULT_TIMEOUT,
        Some(Some(timeout)) => timeout,
        Some(None) => {
            return Reply::error(
                400,
                "timeout must be a number of seconds above 0 and up to 600",
            );
        }
    };

    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") => {
            #[derive(Serialize)]
            struct Status {
                realm: &'static str,
                version: &'static str,
            }
            Reply::json(
                200,
                &Status {
                    realm: ctx.realm,
                    version: env!("CARGO_PKG_VERSION"),
                },
            )
        }
        ("POST", "/lua") => match std::str::from_utf8(&request.body) {
            Ok(code) => match execute(code.to_string(), timeout, ctx) {
                Ok(outcome) => Reply::lua(&outcome, 200),
                Err(reply) => reply,
            },
            Err(_) => Reply::error(400, "the request body is not valid UTF-8"),
        },
        ("GET", "/snapshot") => match execute(SNAPSHOT.to_string(), timeout, ctx) {
            Ok(JobOutcome {
                result: Ok(json), ..
            }) => Reply {
                status: 200,
                content_type: JSON,
                body: json + "\n",
            },
            Ok(outcome) => Reply::lua(&outcome, 500),
            Err(reply) => reply,
        },
        ("POST", "/cleanup") => {
            let call = match request.param("task") {
                None => "RAPI.cleanup()".to_string(),
                Some(task) if is_task_name(task) => format!("RAPI.cleanup(\"{task}\")"),
                Some(_) => {
                    return Reply::error(400, "task may only use letters, digits and underscores");
                }
            };
            let code = format!(
                r#"if not RAPI then error("the RAPI helpers are not loaded in this realm") end return {call}"#
            );
            match execute(code, timeout, ctx) {
                Ok(outcome) => Reply::lua(&outcome, 500),
                Err(reply) => reply,
            }
        }
        (_, "/" | "/snapshot") => Reply::error(405, "use GET"),
        (_, "/lua" | "/cleanup") => Reply::error(405, "use POST"),
        _ => Reply::error(404, "no such endpoint, try /, /lua, /snapshot or /cleanup"),
    }
}

fn parse_timeout(text: &str) -> Option<Duration> {
    let seconds: f64 = text.parse().ok()?;
    (seconds > 0.0 && seconds <= MAX_TIMEOUT_SECONDS).then(|| Duration::from_secs_f64(seconds))
}

fn is_task_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn execute(code: String, timeout: Duration, ctx: &Context) -> Result<JobOutcome, Reply> {
    let (reply, outcome) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let job = Job {
        code,
        cancelled: Arc::clone(&cancelled),
        reply,
    };
    if ctx.events.send(Event::Job(job)).is_err() {
        return Err(Reply::error(503, "the module is shutting down"));
    }

    let deadline = Instant::now() + timeout;
    loop {
        match outcome.recv_timeout(POLL_INTERVAL) {
            Ok(outcome) => return Ok(outcome),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Reply::error(503, "the module unloaded before the code ran"));
            }
            Err(RecvTimeoutError::Timeout) if ctx.stopping() => {
                return Err(Reply::error(503, "the module is shutting down"));
            }
            Err(RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                cancelled.store(true, Ordering::Relaxed);
                // The game may have run it between the last poll and the cancellation.
                return match outcome.try_recv() {
                    Ok(outcome) => Ok(outcome),
                    Err(_) => Err(Reply::error(
                        504,
                        "the game did not run the code in time, so it was dropped. Singleplayer pauses while the game menu is open",
                    )),
                };
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn send(port: u16, request: &str) -> (u16, String) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match TcpStream::connect((Ipv4Addr::LOCALHOST, port)) {
                Ok(stream) => break stream,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Err(err) => panic!("bridge never started listening: {err}"),
            }
        };
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let status = response[9..12].parse().unwrap();
        let body = response.split_once("\r\n\r\n").unwrap().1.to_string();
        (status, body)
    }

    fn post(port: u16, path: &str, body: &str) -> (u16, String) {
        send(
            port,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        )
    }

    fn get(port: u16, path: &str) -> (u16, String) {
        send(
            port,
            &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        )
    }

    /// Stands in for the game's Think hook, answering jobs with `answer` until dropped.
    fn game_thread(
        bridge: Bridge,
        answer: fn(&str) -> Option<JobOutcome>,
    ) -> (Arc<AtomicBool>, JoinHandle<(Bridge, Vec<String>)>) {
        let done = Arc::new(AtomicBool::new(false));
        let handle = {
            let done = Arc::clone(&done);
            thread::spawn(move || {
                let mut ran = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    for event in bridge.drain() {
                        if let Event::Job(job) = event {
                            if job.is_cancelled() {
                                continue;
                            }
                            ran.push(job.code.clone());
                            if let Some(outcome) = answer(&job.code) {
                                job.reply(outcome);
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                (bridge, ran)
            })
        };
        (done, handle)
    }

    fn answer(code: &str) -> Option<JobOutcome> {
        let ok = |result: &str| JobOutcome {
            result: Ok(result.into()),
            output: String::new(),
        };
        match code {
            "return 1" => Some(ok("1")),
            "error()" => Some(JobOutcome {
                result: Err("boom".into()),
                output: "about to fail\n".into(),
            }),
            "hang" => None,
            code if code.starts_with("--") => Some(ok("1")),
            code if code == SNAPSHOT => Some(ok(r#"{"map":"gm_flatgrass"}"#)),
            code if code.ends_with(r#"RAPI.cleanup("props")"#) => Some(ok("removed 1 tasks")),
            code => panic!("unexpected job {code}"),
        }
    }

    #[test]
    fn serves_every_endpoint() {
        let port = 37420;
        let (done, game) = game_thread(Bridge::start(port, "server"), answer);

        assert_eq!(
            get(port, "/"),
            (
                200,
                format!(
                    "{{\"realm\":\"server\",\"version\":\"{}\"}}\n",
                    env!("CARGO_PKG_VERSION")
                )
            )
        );
        assert_eq!(
            post(port, "/lua", "return 1"),
            (200, "{\"ok\":true,\"result\":\"1\"}\n".into())
        );
        assert_eq!(
            post(port, "/lua", "error()"),
            (
                200,
                "{\"ok\":false,\"result\":\"boom\",\"output\":\"about to fail\\n\"}\n".into()
            )
        );
        assert_eq!(
            get(port, "/snapshot"),
            (200, "{\"map\":\"gm_flatgrass\"}\n".into())
        );
        assert_eq!(
            post(port, "/cleanup?task=props", ""),
            (200, "{\"ok\":true,\"result\":\"removed 1 tasks\"}\n".into())
        );
        assert_eq!(post(port, "/cleanup?task=a%22b", "").0, 400);
        assert_eq!(get(port, "/lua").0, 405);
        assert_eq!(get(port, "/nope").0, 404);

        done.store(true, Ordering::Relaxed);
        game.join().unwrap();
    }

    #[test]
    fn sends_100_continue_before_reading_a_large_body() {
        let port = 37423;
        let (done, game) = game_thread(Bridge::start(port, "server"), answer);
        let body = format!("--{}\nreturn 1", "x".repeat(4096));

        let mut stream = loop {
            if let Ok(stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) {
                break stream;
            }
            thread::sleep(Duration::from_millis(20));
        };
        write!(
            stream,
            "POST /lua HTTP/1.1\r\nContent-Length: {}\r\nExpect: 100-continue\r\n\r\n",
            body.len()
        )
        .unwrap();
        let mut interim = [0; 25];
        stream.read_exact(&mut interim).unwrap();
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");

        stream.write_all(body.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(
            response.ends_with("{\"ok\":true,\"result\":\"1\"}\n"),
            "{response}"
        );

        done.store(true, Ordering::Relaxed);
        game.join().unwrap();
    }

    #[test]
    fn drops_code_the_game_did_not_run_in_time() {
        let port = 37421;
        let bridge = Bridge::start(port, "client");
        let (status, body) = post(port, "/lua?timeout=0.3", "return 1");
        assert_eq!(status, 504, "{body}");

        let (done, game) = game_thread(bridge, answer);
        thread::sleep(Duration::from_millis(100));
        done.store(true, Ordering::Relaxed);
        let (_bridge, ran) = game.join().unwrap();
        assert!(ran.is_empty(), "ran {ran:?}");
    }

    #[test]
    fn shuts_down_quickly_with_idle_and_waiting_clients() {
        let port = 37422;
        let bridge = Bridge::start(port, "server");
        let idle = loop {
            if let Ok(stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) {
                break stream;
            }
            thread::sleep(Duration::from_millis(20));
        };
        let waiting = thread::spawn(move || post(port, "/lua", "hang"));
        thread::sleep(Duration::from_millis(200));

        let started = Instant::now();
        drop(bridge);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(waiting.join().unwrap().0, 503);
        drop(idle);
    }
}
