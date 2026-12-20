use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const BIND_RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
struct Request {
    id: String,
    code: String,
}

#[derive(Serialize)]
struct Response<'a> {
    id: &'a str,
    ok: bool,
    result: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    output: &'a str,
}

pub type JobResult = Result<String, String>;

/// What a job printed to the console while it ran, alongside its result.
pub struct JobOutcome {
    pub result: JobResult,
    pub output: String,
}

impl From<JobResult> for JobOutcome {
    fn from(result: JobResult) -> Self {
        JobOutcome {
            result,
            output: String::new(),
        }
    }
}

pub struct Job {
    pub code: String,
    reply: Sender<JobOutcome>,
}

impl Job {
    pub fn reply(self, outcome: JobOutcome) {
        // The client may have disconnected while the job waited for a game tick.
        let _ = self.reply.send(outcome);
    }
}

pub enum Event {
    Log(String),
    Job(Job),
}

/// Represents a bridge that listens for MCP server connections and queues events for the game's main thread.
pub struct Bridge {
    stop: Arc<AtomicBool>,
    events: Receiver<Event>,
    thread: Option<JoinHandle<()>>,
}

impl Bridge {
    pub fn start(port: u16) -> Bridge {
        let stop = Arc::new(AtomicBool::new(false));
        let (events_tx, events) = mpsc::channel();

        let thread = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || listen(port, &stop, &events_tx))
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
        // Before dropping the bridge, signal the background thread to stop and wait for it to finish.
        // Otherwise, the background thread might continue running and access (try to) this DLL after it has been unloaded.
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn log(events: &Sender<Event>, message: String) {
    let _ = events.send(Event::Log(message));
}

fn sleep_unless_stopped(duration: Duration, stop: &AtomicBool) {
    let mut slept = Duration::ZERO;
    while slept < duration && !stop.load(Ordering::Relaxed) {
        thread::sleep(POLL_INTERVAL);
        slept += POLL_INTERVAL;
    }
}

fn listen(port: u16, stop: &AtomicBool, events: &Sender<Event>) {
    let mut reported_bind_error = false;
    let listener = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => break listener,
            Err(err) => {
                if !reported_bind_error {
                    log(
                        events,
                        format!("could not listen on 127.0.0.1:{port} ({err}), retrying"),
                    );
                    reported_bind_error = true;
                }
                sleep_unless_stopped(BIND_RETRY_INTERVAL, stop);
            }
        }
    };

    if let Err(err) = listener.set_nonblocking(true) {
        log(events, format!("could not configure the listener: {err}"));
        return;
    }
    log(events, format!("listening on 127.0.0.1:{port}"));

    thread::scope(|scope| {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, peer)) => {
                    log(events, format!("MCP server connected from {peer}"));
                    scope.spawn(move || {
                        let message = match serve(stream, stop, events) {
                            Ok(()) => format!("MCP server {peer} disconnected"),
                            Err(err) => format!("MCP server {peer} disconnected: {err}"),
                        };
                        log(events, message);
                    });
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => thread::sleep(POLL_INTERVAL),
                Err(err) => {
                    log(events, format!("accept failed: {err}"));
                    thread::sleep(POLL_INTERVAL);
                }
            }
        }
    });
}

/// Serves a single MCP connection, reading requests and sending responses until the connection is closed or the module is stopping.
fn serve(stream: TcpStream, stop: &AtomicBool, events: &Sender<Event>) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(POLL_INTERVAL))?; // Check if we should stop between read attempts

    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    // read_until keeps partial data in the buffer (the Vec) that has been read so far,
    // which read_line does not guarantee when the timeout splits a multi-byte character.
    let mut line = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        // Will not always read until a full line is available, due to the read timeout.
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return Ok(()),
            Ok(_) if line.ends_with(b"\n") => {
                writer.write_all(respond(&line, stop, events).as_bytes())?;
                line.clear();
            }
            Ok(_) => return Ok(()),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(err),
        }
    }

    Ok(())
}

fn respond(line: &[u8], stop: &AtomicBool, events: &Sender<Event>) -> String {
    let (id, outcome) = match serde_json::from_slice::<Request>(line) {
        Ok(request) => (request.id, execute(request.code, stop, events)),
        Err(err) => (
            String::new(),
            Err(format!("invalid request: {err}")).into(),
        ),
    };

    let (ok, result) = match &outcome.result {
        Ok(output) => (true, output),
        Err(error) => (false, error),
    };

    let mut response = serde_json::to_string(&Response {
        id: &id,
        ok,
        result,
        output: &outcome.output,
    })
    .expect("a struct of strings and a bool always serializes");
    response.push('\n');
    response
}

fn execute(code: String, stop: &AtomicBool, events: &Sender<Event>) -> JobOutcome {
    let (reply, outcome) = mpsc::channel();
    if events.send(Event::Job(Job { code, reply })).is_err() {
        return Err("the module is shutting down".to_string()).into();
    }

    loop {
        match outcome.recv_timeout(POLL_INTERVAL) {
            Ok(outcome) => return outcome,
            Err(RecvTimeoutError::Disconnected) => {
                return Err("the module unloaded before the code ran".to_string()).into();
            }
            Err(RecvTimeoutError::Timeout) if stop.load(Ordering::Relaxed) => {
                return Err("the module is shutting down".to_string()).into();
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn connect(port: u16) -> TcpStream {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match TcpStream::connect((Ipv4Addr::LOCALHOST, port)) {
                Ok(stream) => return stream,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Err(err) => panic!("bridge never started listening: {err}"),
            }
        }
    }

    #[test]
    fn runs_jobs_on_the_draining_thread_and_shuts_down_with_a_client_attached() {
        let port = 37420;
        let bridge = Bridge::start(port);
        let mut client = connect(port);
        client
            .write_all(
                b"{\"id\":\"a\",\"code\":\"return 1\"}\n{\"id\":\"b\",\"code\":\"error()\"}\n",
            )
            .unwrap();

        let reader = thread::spawn(move || {
            let mut lines = BufReader::new(client).lines();
            [
                lines.next().unwrap().unwrap(),
                lines.next().unwrap().unwrap(),
            ]
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut answered = 0;
        while answered < 2 && Instant::now() < deadline {
            for event in bridge.drain() {
                if let Event::Job(job) = event {
                    let outcome = if job.code == "return 1" {
                        Ok("1".to_string()).into()
                    } else {
                        JobOutcome {
                            result: Err("boom".into()),
                            output: "about to fail\n".into(),
                        }
                    };
                    job.reply(outcome);
                    answered += 1;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }

        let [first, second] = reader.join().unwrap();
        assert_eq!(first, r#"{"id":"a","ok":true,"result":"1"}"#);
        assert_eq!(second, r#"{"id":"b","ok":false,"result":"boom","output":"about to fail\n"}"#);

        let _still_connected = connect(port);
        let started = Instant::now();
        drop(bridge);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
