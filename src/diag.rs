// Copyright (c) 2026 Ouranix Contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Local diagnostic bundle exporter (`ouranix diag` and `GET /api/diag` / `GET /api/diag/bundle`).
//!
//! Packages `doctor.json`, the redacted 50-entry tool call ring buffer (`tool_calls_ring.json`),
//! environment/world health metadata, `audit_tail.jsonl` (last 200 lines), and `atlas_diag.json`
//! into a single self-contained `.zip` safe to attach to GitHub Issues or QQ Group `1134551346`.
//! Zero user secrets, tokens, or voxel world dumps are included.

use crate::audit_log::{TOOL_CALL_RING_CAPACITY, ToolCallRingEntry};
use crate::doctor::DoctorReport;
use crate::projects::CorruptedWorldEntry;
use serde_json::{Value, json};
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

pub struct DiagBundleInput {
    pub data_dir: PathBuf,
    pub doctor: DoctorReport,
    pub recent_tool_calls: Vec<ToolCallRingEntry>,
    pub live_server_reached: bool,
    pub workflows: Vec<Value>,
    pub corrupted_worlds: Vec<CorruptedWorldEntry>,
}

/// Reconstruct up to `limit` recent tool call entries from `<data_dir>/audit.jsonl` when running
/// `ouranix diag` offline (without a live server running).
pub fn load_offline_tool_calls_from_audit(
    audit_path: &Path,
    limit: usize,
) -> Vec<ToolCallRingEntry> {
    let Ok(raw) = fs::read_to_string(audit_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(limit.max(1));
    for (idx, line) in lines[start..].iter().enumerate() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let channel = v.get("channel").and_then(|s| s.as_str()).unwrap_or("audit");
        if channel != "mcp" && channel != "tcp" {
            continue;
        }
        let op = v
            .get("op")
            .and_then(|s| s.as_str())
            .unwrap_or("unknown")
            .to_string();
        let status = v.get("status").and_then(|s| s.as_str()).unwrap_or("ok");
        let err_msg = v
            .get("error")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string());
        let error_code = if status == "ok" {
            None
        } else {
            err_msg
                .as_deref()
                .map(|m| crate::mcp::classify_tool_error(&op, m).code.to_string())
        };
        out.push(ToolCallRingEntry {
            seq: (idx + 1) as u64,
            ts_unix_ms: v.get("ts_unix_ms").and_then(|n| n.as_u64()).unwrap_or(0),
            transport: channel.to_string(),
            tool: op,
            world_id: v
                .get("world_id")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string()),
            args_summary: v.get("args_summary").cloned().unwrap_or_else(|| json!({})),
            duration_ms: v.get("duration_ms").and_then(|n| n.as_u64()).unwrap_or(0),
            ok: status == "ok",
            error_code,
            error_message: err_msg,
            world_revision: None,
        });
    }
    if out.len() > TOOL_CALL_RING_CAPACITY {
        let drop_n = out.len() - TOOL_CALL_RING_CAPACITY;
        out.drain(0..drop_n);
    }
    out
}

/// Attempt to query a live local Ouranix server (`GET /api/diag`) with a short timeout to obtain
/// its in-memory 50-entry tool call ring buffer and workflow metadata.
pub fn try_fetch_live_diag(
    host: &str,
    port: u16,
    auth_token: Option<&str>,
) -> Option<(Vec<ToolCallRingEntry>, Vec<Value>)> {
    if port == 0 {
        return None;
    }
    let url = format!("http://{}:{}/api/diag", host, port);
    let cfg = ureq::Agent::config_builder()
        .timeout_connect(Some(std::time::Duration::from_millis(800)))
        .timeout_global(Some(std::time::Duration::from_millis(2000)))
        .build();
    let agent: ureq::Agent = cfg.into();
    let mut req = agent.get(&url).header("Accept", "application/json");
    if let Some(tok) = auth_token.map(str::trim).filter(|t| !t.is_empty()) {
        req = req.header("Authorization", &format!("Bearer {}", tok));
    }
    let resp = req.call().ok()?;
    let mut body = Vec::new();
    resp.into_body()
        .into_reader()
        .take(2 * 1024 * 1024)
        .read_to_end(&mut body)
        .ok()?;
    let parsed: Value = serde_json::from_slice(&body).ok()?;
    let calls: Vec<ToolCallRingEntry> = parsed
        .get("recent_tool_calls")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let workflows = parsed
        .get("workflows")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Some((calls, workflows))
}

fn read_audit_tail(audit_path: &Path, max_lines: usize) -> Option<String> {
    let raw = fs::read_to_string(audit_path).ok()?;
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let mut out = String::new();
    for line in &lines[start..] {
        // Belt-and-suspenders scrub: re-redact any JSON line carrying sensitive fields
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            let safe = crate::audit_log::summarize_args_redacted(&v);
            if let Ok(s) = serde_json::to_string(&safe) {
                out.push_str(&s);
                out.push('\n');
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

/// Assemble a complete, secret-redacted diagnostic ZIP archive in memory.
pub fn build_diag_zip_bytes(input: &DiagBundleInput) -> Result<Vec<u8>, String> {
    let mut cursor = Cursor::new(Vec::<u8>::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        let readme = format!(
            "Ouranix Diagnostic Bundle (v{})\n\
             ================================================================\n\
             Safe to share in GitHub Issues or QQ Group 1134551346.\n\
             - Contains NO auth tokens, NO passwords, NO Mojang textures, and NO world voxel data.\n\
             \n\
             Included files:\n\
             - doctor.json               : Full environment health check (ffmpeg, client_jars, GPU, ports, projects)\n\
             - tool_calls_ring.json      : Last {} tool calls (redacted args, duration_ms, error_code, world_revision)\n\
             - environment.json          : OS/arch, version, data_dir, safe_mode, workflow metadata & corrupted file list\n\
             - audit_tail.jsonl          : Last 200 redacted entries from audit.jsonl (if present)\n\
             - atlas_diag.json           : Texture atlas diagnostic metadata (if present)\n\
             - user_config_redacted.json : Non-secret UI preferences from ouranix_config.json (if present)\n",
            env!("CARGO_PKG_VERSION"),
            TOOL_CALL_RING_CAPACITY
        );
        zip.start_file("README_DIAG.txt", opts)
            .map_err(|e| format!("Zip write README failed: {}", e))?;
        zip.write_all(readme.as_bytes())
            .map_err(|e| format!("Zip write README failed: {}", e))?;

        let doctor_js = serde_json::to_string_pretty(&input.doctor)
            .map_err(|e| format!("Serialize doctor.json failed: {}", e))?;
        zip.start_file("doctor.json", opts)
            .map_err(|e| format!("Zip write doctor.json failed: {}", e))?;
        zip.write_all(doctor_js.as_bytes())
            .map_err(|e| format!("Zip write doctor.json failed: {}", e))?;

        let ring_js = serde_json::to_string_pretty(&json!({
            "capacity": TOOL_CALL_RING_CAPACITY,
            "count": input.recent_tool_calls.len(),
            "source": if input.live_server_reached { "live_server_ring" } else { "offline_audit_tail" },
            "calls": input.recent_tool_calls,
        }))
        .map_err(|e| format!("Serialize tool_calls_ring.json failed: {}", e))?;
        zip.start_file("tool_calls_ring.json", opts)
            .map_err(|e| format!("Zip write tool_calls_ring.json failed: {}", e))?;
        zip.write_all(ring_js.as_bytes())
            .map_err(|e| format!("Zip write tool_calls_ring.json failed: {}", e))?;

        let env_js = serde_json::to_string_pretty(&json!({
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "data_dir": input.data_dir.to_string_lossy(),
            "safe_mode": input.doctor.safe_mode,
            "live_server_reached": input.live_server_reached,
            "workflows": input.workflows,
            "corrupted_worlds": input.corrupted_worlds,
        }))
        .map_err(|e| format!("Serialize environment.json failed: {}", e))?;
        zip.start_file("environment.json", opts)
            .map_err(|e| format!("Zip write environment.json failed: {}", e))?;
        zip.write_all(env_js.as_bytes())
            .map_err(|e| format!("Zip write environment.json failed: {}", e))?;

        if let Some(tail) = read_audit_tail(&input.data_dir.join("audit.jsonl"), 200) {
            zip.start_file("audit_tail.jsonl", opts)
                .map_err(|e| format!("Zip write audit_tail.jsonl failed: {}", e))?;
            zip.write_all(tail.as_bytes())
                .map_err(|e| format!("Zip write audit_tail.jsonl failed: {}", e))?;
        }

        let atlas_diag_path = input.data_dir.join("assets").join(".atlas_diag.json");
        if let Ok(raw) = fs::read_to_string(&atlas_diag_path) {
            zip.start_file("atlas_diag.json", opts)
                .map_err(|e| format!("Zip write atlas_diag.json failed: {}", e))?;
            zip.write_all(raw.as_bytes())
                .map_err(|e| format!("Zip write atlas_diag.json failed: {}", e))?;
        }

        let cfg_path = input.data_dir.join("ouranix_config.json");
        if let Ok(raw) = fs::read_to_string(&cfg_path)
            && let Ok(v) = serde_json::from_str::<Value>(&raw)
        {
            let scrubbed = crate::audit_log::summarize_args_redacted(&v);
            if let Ok(s) = serde_json::to_string_pretty(&scrubbed) {
                zip.start_file("user_config_redacted.json", opts)
                    .map_err(|e| format!("Zip write user_config_redacted.json failed: {}", e))?;
                zip.write_all(s.as_bytes())
                    .map_err(|e| format!("Zip write user_config_redacted.json failed: {}", e))?;
            }
        }

        zip.finish()
            .map_err(|e| format!("Finalize diagnostic ZIP failed: {}", e))?;
    }
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit_log::AuditLogger;
    use crate::doctor::{DoctorOptions, run_doctor};

    #[test]
    fn test_ring_buffer_cap_50_and_diag_zip_contents() {
        let logger = AuditLogger::noop();
        for i in 0..75u64 {
            logger.record_tool_call(ToolCallRingEntry {
                seq: 0,
                ts_unix_ms: 1_700_000_000_000 + i,
                transport: "mcp".to_string(),
                tool: format!("ouranix_tool_{}", i),
                world_id: Some("default".to_string()),
                args_summary: json!({ "i": i }),
                duration_ms: 4,
                ok: i % 5 != 0,
                error_code: if i % 5 == 0 {
                    Some("BLOCK_UNKNOWN".to_string())
                } else {
                    None
                },
                error_message: None,
                world_revision: Some(i),
            });
        }
        let recent = logger.recent_tool_calls();
        assert_eq!(recent.len(), TOOL_CALL_RING_CAPACITY);
        assert_eq!(recent[0].tool, "ouranix_tool_25");
        assert_eq!(recent[49].tool, "ouranix_tool_74");

        let tmp = std::env::temp_dir().join(format!("ouranix_diag_zip_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let doc = run_doctor(&DoctorOptions {
            data_dir: tmp.clone(),
            host: "127.0.0.1".into(),
            port: 0,
            tcp_port: 0,
            no_gpu: true,
            live_server: false,
            safe_mode: false,
        });
        let zip_bytes = build_diag_zip_bytes(&DiagBundleInput {
            data_dir: tmp.clone(),
            doctor: doc,
            recent_tool_calls: recent,
            live_server_reached: true,
            workflows: vec![],
            corrupted_worlds: vec![],
        })
        .unwrap();

        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let names: Vec<String> = archive
            .file_names()
            .map(|name| name.unwrap().into_owned())
            .collect();
        assert!(names.contains(&"README_DIAG.txt".to_string()));
        assert!(names.contains(&"doctor.json".to_string()));
        assert!(names.contains(&"tool_calls_ring.json".to_string()));
        assert!(names.contains(&"environment.json".to_string()));

        let mut ring_txt = String::new();
        archive
            .by_name("tool_calls_ring.json")
            .unwrap()
            .read_to_string(&mut ring_txt)
            .unwrap();
        let ring_v: Value = serde_json::from_str(&ring_txt).unwrap();
        assert_eq!(ring_v["count"], 50);
        assert_eq!(ring_v["calls"][49]["tool"], "ouranix_tool_74");

        let _ = fs::remove_dir_all(&tmp);
    }
}
