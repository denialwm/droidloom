//! Denial's CPU floor for the app that draws a task.
//!
//! Denial sends each task's window surface a utilization floor (frame
//! timeline `cpu_floor`) for the threads that make its content: while the
//! user interacts with the window, and while the window, fullscreen, shows
//! fewer frames than its rate. Those threads are the app's, which run as the
//! app's own user, so droidloomd, which owns the cell, gives them the floor
//! (its `cpu_floor` request). Requests leave from one worker thread, so a
//! busy daemon never holds a frame, and only each package's newest floor is
//! sent.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::Duration;

const CONTROL_SOCKET: &str = "/run/droidloom/control.sock";
const TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Floors(Option<mpsc::Sender<(String, u32)>>);

impl Floors {
    pub fn new() -> Self {
        let (sender, receiver) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("droidloom-cpu-floor".into())
            .spawn(move || run(&receiver));
        if let Err(error) = &worker {
            eprintln!("Droidloom CPU floors unavailable: {error}");
        }
        Self(worker.ok().map(|_| sender))
    }

    /// Gives `package`'s threads `utilization` (0..=1024).
    pub fn set(&self, package: &str, utilization: u32) {
        if let Some(sender) = &self.0 {
            let _ = sender.send((package.to_owned(), utilization));
        }
    }
}

fn run(receiver: &mpsc::Receiver<(String, u32)>) {
    while let Ok((package, utilization)) = receiver.recv() {
        let mut newest = BTreeMap::from([(package, utilization)]);
        while let Ok((package, utilization)) = receiver.try_recv() {
            newest.insert(package, utilization);
        }
        for (package, utilization) in newest {
            if let Err(error) = request(&package, utilization) {
                eprintln!("Droidloom CPU floor {utilization} for {package}: {error}");
            }
        }
    }
}

fn request(package: &str, utilization: u32) -> Result<(), String> {
    let mut stream = UnixStream::connect(CONTROL_SOCKET).map_err(|error| error.to_string())?;
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    let _ = stream.set_write_timeout(Some(TIMEOUT));
    let body = serde_json::json!({
        "command": "cpu_floor",
        "package": package,
        "user": 0,
        "utilization": utilization,
    });
    stream
        .write_all(body.to_string().as_bytes())
        .and_then(|()| stream.shutdown(std::net::Shutdown::Write))
        .map_err(|error| error.to_string())?;
    let mut reply = String::new();
    stream
        .take(64 * 1024)
        .read_to_string(&mut reply)
        .map_err(|error| error.to_string())?;
    let reply: serde_json::Value =
        serde_json::from_str(reply.trim()).map_err(|error| error.to_string())?;
    if reply["ok"] == true {
        Ok(())
    } else {
        Err(reply["message"].as_str().unwrap_or("refused").to_owned())
    }
}
