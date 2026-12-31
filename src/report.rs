//! Optional local log. Keep recording independent of the GUI's 500-line view.
use crate::{
    error::FlowError,
    messages::{ActionRequest, UiMessage},
    storage,
};
use std::{
    io::Write,
    sync::mpsc::{channel, Sender},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn record(
    req: ActionRequest,
    ui: &Sender<UiMessage>,
    dispatch: impl FnOnce(ActionRequest, &Sender<UiMessage>) -> Result<String, FlowError>,
) -> Result<String, FlowError> {
    if req.dry_run || !req.save_report {
        return dispatch(req, ui);
    }
    let dir = req.root.join(".flow-reports");
    storage::ensure_private_dir(&dir)?;
    let mut temp = storage::temp_file(&dir, ".log")?;
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dest = dir.join(format!("flow-{id}.log"));
    let root = req.root.to_string_lossy().into_owned();
    writeln!(temp.writer(), "job={id} action={:?}", req.action)?;

    // Always forward messages, even if a report write fails. Do not turn an
    // interrupted job into a success or lose the reason for a failed batch.
    let (result, log_status) = std::thread::scope(|s| {
        let (tx, rx) = channel();
        let writer = temp.writer();
        let base = &root;
        let relay = s.spawn(move || {
            let mut status = Ok(());
            for message in rx {
                if let UiMessage::Log(line) = &message {
                    status = status.and_then(|_| writeln!(writer, "{:?}", line.replace(base, ".")));
                }
                let _ = ui.send(message);
            }
            status
        });
        let outcome = dispatch(req, &tx);
        drop(tx);
        (
            outcome,
            relay
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("reporter stopped"))),
        )
    });
    let end = match &result {
        Ok(line) => format!("completed: {line}"),
        Err(FlowError::Cancelled) => "cancelled".into(),
        Err(e) => format!("failed: {e}"),
    };
    let saved = log_status
        .and_then(|_| writeln!(temp.writer(), "result={:?}", end.replace(&root, ".")))
        .map_err(FlowError::from)
        .and_then(|()| storage::publish(temp, &dest));
    if let Err(e) = saved {
        let _ = ui.send(UiMessage::Log(format!("report failed: {e}")));
        result?;
        return Err(FlowError::Other(format!(
            "task completed but report failed: {e}"
        )));
    }
    let _ = ui.send(UiMessage::Log(format!("report: {}", dest.display())));
    result
}
