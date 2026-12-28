//! Keep the upload within the inspection limit. The verified archive stays intact.

use super::{
    build_logs_put_request, fence_for, find_secret_in_loose_text, json_stringify, output_refused,
    read_regular_file, sanitize_inline, sha256_hex, CmdErr, VerifiedStep, EXIT_POLICY,
};
use std::path::Path;

pub(super) const INPUT_LIMIT: usize = 8 * 1024 * 1024;

pub(super) fn too_large() -> CmdErr {
    CmdErr::new(EXIT_POLICY, "log upload exceeds the 8 MiB inspection limit")
}

pub(super) fn markdown_budget(message: &str) -> Result<usize, CmdErr> {
    // Reserve the longest update id so a dry run also covers a file update.
    // Each group of up to three input bytes takes four JSON-safe characters.
    let empty = build_logs_put_request("", "", "", message, Some(&"0".repeat(64)));
    let overhead = json_stringify(&empty.body).len();
    Ok(INPUT_LIMIT.checked_sub(overhead).ok_or_else(too_large)? / 4 * 3)
}

pub(super) fn render(
    root: &Path,
    header: &str,
    steps: &[VerifiedStep],
    budget: usize,
    env_secrets: &[(String, String)],
) -> Result<String, CmdErr> {
    let mut budget = budget.checked_sub(header.len()).ok_or_else(too_large)?;
    let mut headings = Vec::with_capacity(steps.len());
    let mut logs = 0;
    for step in steps {
        let heading = format!(
            "\n## {} ({}, exit {})\n\n",
            sanitize_inline(&step.id),
            step.status,
            step.exit
        );
        budget = budget.checked_sub(heading.len()).ok_or_else(too_large)?;
        headings.push(heading);
        logs += usize::from(!step.log.is_empty());
    }

    // Keep the original document when it fits, even for uneven step sizes.
    // Only a large report needs a second pass with a share for every log.
    let share = budget / logs.max(1);
    'pass: for compact in [false, true] {
        let mut out = header.to_string();
        let mut left = budget;
        for (step, heading) in steps.iter().zip(&headings) {
            out.push_str(heading);
            if step.log.is_empty() {
                continue;
            }
            let bytes = read_regular_file(root, &step.log)?;
            let text = String::from_utf8_lossy(&bytes);
            let limit = if compact { share } else { left };
            let block = match fenced(&text, limit) {
                Some(full) => full,
                None if !compact => continue 'pass,
                None => {
                    // The final Markdown scan cannot see the omitted middle.
                    if let Some(hit) = find_secret_in_loose_text(&text, env_secrets) {
                        return Err(output_refused(&hit));
                    }
                    excerpt(&text, &bytes, limit)?
                }
            };
            left -= block.len();
            out.push_str(&block);
        }
        return Ok(out);
    }
    Err(too_large())
}

fn fenced(text: &str, limit: usize) -> Option<String> {
    if text.len() > limit {
        return None;
    }
    let fence = fence_for(text);
    let end = if text.ends_with('\n') { "" } else { "\n" };
    if text.len() + fence.len() * 2 + end.len() + 2 > limit {
        return None;
    }
    Some(format!("{fence}\n{text}{end}{fence}\n"))
}

fn excerpt(text: &str, bytes: &[u8], limit: usize) -> Result<String, CmdErr> {
    let mut note = format!(
        "Full log in the report archive ({} bytes, SHA-256 `{}`).\n\n",
        bytes.len(),
        sha256_hex(bytes)
    );
    let room = limit.checked_sub(note.len()).ok_or_else(too_large)?;
    let mut edge = (room / 2).min(16 * 1024).min(text.len() / 2);
    while edge > 0 {
        let mut start = edge;
        let mut end = text.len() - edge;
        while !text.is_char_boundary(start) {
            start -= 1;
        }
        while !text.is_char_boundary(end) {
            end += 1;
        }
        let sample = format!("{}\n[... omitted ...]\n{}", &text[..start], &text[end..]);
        if let Some(preview) = fenced(&sample, room) {
            note.push_str(&preview);
            break;
        }
        edge /= 2;
    }
    Ok(note)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn step(name: &str) -> VerifiedStep {
        VerifiedStep {
            id: name.into(),
            status: "pass".into(),
            cmd: String::new(),
            exit: 0,
            duration_ms: 0,
            log: format!("{name}.log"),
            allow_fail: false,
        }
    }

    #[test]
    fn budget_counts_the_encoded_update_including_json_escapes() {
        let message = "write \"logs\"\n";
        let budget = markdown_budget(message).unwrap();
        let size = |len| {
            let put = build_logs_put_request(
                "x/y",
                "r.md",
                &"a".repeat(len),
                message,
                Some(&"b".repeat(64)),
            );
            json_stringify(&put.body).len()
        };
        assert!(size(budget) <= 8 * 1024 * 1024);
        assert!(size(budget + 1) > 8 * 1024 * 1024);
    }

    #[test]
    fn logs_share_one_budget_and_keep_the_raw_digests_and_tail() {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            "start\n{}\n{}\nend",
            "`".repeat(192),
            "abc\u{1f9ed}".repeat(128)
        );
        let steps = [step("one"), step("two"), step("three")];
        for (st, log) in steps.iter().zip([body.as_str(), body.as_str(), "small"]) {
            fs::write(dir.path().join(&st.log), log).unwrap();
        }
        let summary = render(dir.path(), "header", &steps, 2000, &[]).unwrap();
        assert!(summary.len() <= 2000);
        assert_eq!(summary.matches(&sha256_hex(body.as_bytes())).count(), 2);
        assert_eq!(summary.matches("[... omitted ...]").count(), 2);
        assert_eq!(summary.matches("start\n").count(), 2);
        assert_eq!(summary.matches("\nend\n").count(), 2);
        assert!(summary.ends_with("\n```\nsmall\n```\n"));
        assert_eq!(
            render(dir.path(), "header", &steps, 50, &[])
                .unwrap_err()
                .code,
            EXIT_POLICY
        );

        let full = render(dir.path(), "header", &steps, 4096, &[]).unwrap();
        assert_eq!(full.matches(&body).count(), 2);
        assert_eq!(
            render(dir.path(), "header", &steps, full.len(), &[]).unwrap(),
            full
        );
    }

    #[test]
    fn scan_covers_an_escaped_value_in_the_omitted_middle() {
        let dir = tempfile::tempdir().unwrap();
        let filler = "a".repeat(4096);
        let log = format!(r#"{filler} "pri\u0076ate-value" {filler}"#);
        fs::write(dir.path().join("one.log"), &log).unwrap();
        let secrets = [("SAMPLE".to_string(), "private-value".to_string())];
        let err = render(dir.path(), "", &[step("one")], 700, &secrets).unwrap_err();
        assert_eq!(err.code, EXIT_POLICY);
        assert!(err.msg.contains("SAMPLE"));
        assert!(!err.msg.contains("private-value"));
        assert_eq!(fs::read_to_string(dir.path().join("one.log")).unwrap(), log);
    }
}
