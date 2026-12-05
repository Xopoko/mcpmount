use std::fmt;
use std::io::{self, Write};
use std::sync::OnceLock;
use std::sync::mpsc::{self, SyncSender};
use std::time::Duration;

struct Line {
    text: String,
    complete: Option<Completion>,
}

type Completion = Box<dyn FnOnce(io::Result<()>) + Send>;

static OUTPUT: OnceLock<SyncSender<Line>> = OnceLock::new();

pub fn install() -> io::Result<()> {
    let (send, receive) = mpsc::sync_channel::<Line>(32);
    // stderr can belong to a stopped reader. No request or shutdown path joins this worker.
    std::thread::Builder::new()
        .name("mcpfs-stderr".into())
        .spawn(move || {
            for line in receive {
                let result = writeln!(io::stderr().lock(), "{}", line.text);
                if let Some(complete) = line.complete {
                    complete(result);
                }
            }
        })?;
    let _ = OUTPUT.set(send);
    mcpfs_vfs::set_diagnostic_sink(report);
    Ok(())
}

pub fn report(args: fmt::Arguments<'_>) {
    queue(args, None);
}

pub fn report_result(
    args: fmt::Arguments<'_>,
    complete: impl FnOnce(io::Result<()>) + Send + 'static,
) {
    queue(args, Some(Box::new(complete)));
}

pub fn report_at_exit(args: fmt::Arguments<'_>) {
    let (reply, result) = mpsc::sync_channel(1);
    report_result(args, move |outcome| {
        let _ = reply.try_send(outcome);
    });
    // Let an ordinary terminal see the last diagnostic before this process exits.
    let _ = result.recv_timeout(Duration::from_millis(100));
}

fn queue(args: fmt::Arguments<'_>, complete: Option<Completion>) {
    if let Some(output) = OUTPUT.get() {
        let mut text = args.to_string();
        text.truncate(text.floor_char_boundary(4096));
        let _ = output.try_send(Line { text, complete });
    }
}
