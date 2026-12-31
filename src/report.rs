//! Optional local log. Keep recording independent of the GUI's 500-line view.
use crate::{
    error::FlowError,
    messages::{ActionRequest, UiMessage},
    storage,
};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::mpsc::{channel, Sender},
    time::{SystemTime, UNIX_EPOCH},
};

// Resolve the names from the confirmed request, even for destinations which
// don't exist yet. Paths outside the root are relative to it too.
fn relative(root: &Path, path: &Path) -> PathBuf {
    let mut prefix = PathBuf::new();
    for base in root.ancestors() {
        if let Ok(rest) = path.strip_prefix(base) {
            if prefix.as_os_str().is_empty() {
                prefix.push(".");
            }
            if !rest.as_os_str().is_empty() {
                prefix.push(rest);
            }
            return prefix;
        }
        prefix.push("..");
    }
    // Requests prepared by the GUI contain absolute Linux paths.
    PathBuf::from("[unresolved path]")
}

// UI messages also contain free text. Match only complete configured path
// prefixes and never reprocess the relative paths we emit.
fn report_line(line: &str, paths: &[(String, String)]) -> String {
    let mut out = String::new();
    let mut cursor = 0;
    for (start, _) in line.match_indices('/') {
        if start < cursor
            || (start > 0 && !line[..start].ends_with([' ', '\t', '\n', '(', '"', '\'', '=']))
        {
            continue;
        }
        // A space or punctuation may belong to a sibling's filename.
        // Prefer an actual directory boundary to a guessed end of text.
        let mut matched = None;
        for (path, label) in paths {
            let Some(rest) = line[start..].strip_prefix(path) else {
                continue;
            };
            if rest.is_empty() || rest.starts_with('/') {
                matched = Some((path, label));
                break;
            }
            if matched.is_none() && rest.starts_with([':', ' ', ')', '"', '\'', ',']) {
                matched = Some((path, label));
            }
        }
        if let Some((path, label)) = matched {
            out.push_str(&line[cursor..start]);
            out.push_str(label);
            cursor = start + path.len();
        }
    }
    out.push_str(&line[cursor..]);
    out
}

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
    writeln!(temp.writer(), "job={id} action={:?}", req.action)?;
    let mut paths = Vec::new();
    for (field, path) in [
        ("root", Some(&req.root)),
        ("compress_source", req.compress_source.as_ref()),
        ("compress_output", req.compress_output.as_ref()),
        ("preview_source", req.preview_source.as_ref()),
        ("preview_output", req.preview_output.as_ref()),
        ("index_scan", req.index_scan_root.as_ref()),
        ("index_file", req.index_path.as_ref()),
    ] {
        if let Some(path) = path {
            let label = relative(&req.root, path);
            writeln!(temp.writer(), "{field}={label:?}")?;
            paths.push((
                path.to_string_lossy().trim_end_matches('/').to_owned(),
                label.to_string_lossy().into_owned(),
            ));
        }
    }
    paths.sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));

    // Always forward messages, even if a report write fails. Do not turn an
    // interrupted job into a success or lose the reason for a failed batch.
    let (result, log_status) = std::thread::scope(|s| {
        let (tx, rx) = channel();
        let writer = temp.writer();
        let paths = &paths;
        let relay = s.spawn(move || {
            let mut status = Ok(());
            for message in rx {
                if let UiMessage::Log(line) = &message {
                    status =
                        status.and_then(|_| writeln!(writer, "{:?}", report_line(line, paths)));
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
        .and_then(|_| writeln!(temp.writer(), "result={:?}", report_line(&end, &paths)))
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
