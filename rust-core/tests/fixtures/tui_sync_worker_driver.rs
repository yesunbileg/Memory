//! Synthetic PTY fixture only; not an installed TUI or progress renderer.
#[path = "../../src/bin/memory-rust-terminal/sync_worker.rs"]
mod sync_worker;
use sync_worker::*;
use std::{io::{self, BufRead, Write}, process::{Child, Command, ExitStatus, Stdio}, time::{Duration, Instant}};

// The fixture is a single direct child, with no descendants and no output
// pipe. This is deliberately not the configured provider adapter.
struct Synthetic(Child);
impl Worker for Synthetic {
    fn request_stop(&mut self) -> io::Result<()> { Ok(()) } // ignore to test escalation
    fn force_stop(&mut self) -> io::Result<()> { self.0.kill() }
    fn try_reap(&mut self) -> io::Result<Option<ExitStatus>> { self.0.try_wait() }
    fn force_reap(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); }
}
fn main() -> io::Result<()> {
    let binding = Binding { generation: 1, device: 2, inode: 3 };
    let changed = Binding { generation: 2, ..binding };
    let mut lifecycle = Lifecycle::new(Duration::from_millis(30));
    let mut ticket = None;
    let mut starts = 0;
    let mut pid = 0;
    println!("READY");
    io::stdout().flush()?;
    for line in io::stdin().lock().lines() {
        match line?.as_str() {
            "/sync" => match lifecycle.reserve(binding) {
                Admission::Reserved(t) => {
                    ticket = Some(t);
                    assert!(lifecycle.start(t, binding, || {
                        let child = Command::new("/bin/sleep").arg("60")
                            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
                        pid = child.id(); starts += 1; Ok(Synthetic(child))
                    })?);
                    println!("START {pid} {starts}");
                }
                Admission::Rejoined(t) => {
                    assert_eq!(ticket, Some(t));
                    assert!(!lifecycle.start(t, binding, || panic!("duplicate spawn"))?);
                    println!("REJOIN {pid} {starts}");
                }
                Admission::Busy => println!("BUSY"),
            },
            "hide" => { assert!(lifecycle.hide(ticket.unwrap())); println!("HIDDEN {}", lifecycle.visible()); }
            "stale" => {
                assert_eq!(lifecycle.reserve(changed), Admission::Busy);
                assert!(!lifecycle.cancel(ticket.unwrap(), changed, Instant::now())?);
                println!("STALE_REFUSED");
            }
            "stop" => {
                let now = Instant::now();
                assert!(lifecycle.cancel(ticket.unwrap(), binding, now)?);
                assert!(!lifecycle.cancel(ticket.unwrap(), binding, now)?);
                assert_eq!(lifecycle.state(), State::Stopping);
                println!("STOPPING");
                io::stdout().flush()?;
                let deadline = now + Duration::from_secs(3);
                loop {
                    if let Some(done) = lifecycle.tick(Instant::now())? {
                        assert_eq!(done.ticket, ticket.unwrap());
                        assert!(done.cancelled && !done.status.success());
                        println!("REAPED {pid} {starts}"); break;
                    }
                    assert!(Instant::now() < deadline, "reap timeout");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            "quit" => break,
            _ => panic!("invalid fixture command"),
        }
        io::stdout().flush()?;
    }
    Ok(())
}
