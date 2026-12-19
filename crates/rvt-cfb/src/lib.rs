use rvt_protocol::{CentralIdentity, RvtFileInfo, WorksharingMode};
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CfbError {
    #[error("failed to open file '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("file '{0}' is not a valid OLE compound document (expected .rvt/.rfa)")]
    NotCompoundFile(String),
    #[error("BasicFileInfo stream not found in '{0}'")]
    MissingBasicFileInfo(String),
}

pub fn inspect_rvt_file(path: impl AsRef<Path>) -> Result<RvtFileInfo, CfbError> {
    let path_ref = path.as_ref();
    let path_str = path_ref.to_string_lossy().into_owned();
    let file = File::open(path_ref).map_err(|source| CfbError::Io {
        path: path_str.clone(),
        source,
    })?;
    let file_size_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);

    let mut comp = cfb::CompoundFile::open(file)
        .map_err(|_| CfbError::NotCompoundFile(path_str.clone()))?;

    let stream_name = if comp.exists("BasicFileInfo") {
        "BasicFileInfo"
    } else if comp.exists("/BasicFileInfo") {
        "/BasicFileInfo"
    } else {
        return Err(CfbError::MissingBasicFileInfo(path_str));
    };

    let mut stream = comp
        .open_stream(stream_name)
        .map_err(|_| CfbError::MissingBasicFileInfo(path_str.clone()))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|source| CfbError::Io {
            path: path_str.clone(),
            source,
        })?;

    let decoded = decode_basic_file_info_bytes(&raw);
    let mut info = parse_basic_file_info_text(&decoded, path_str, file_size_bytes);

    if info.cloud_model_guid.is_none() && comp.exists("TransmissionData") {
        if let Ok(mut td) = comp.open_stream("TransmissionData") {
            let mut td_raw = Vec::new();
            if td.read_to_end(&mut td_raw).is_ok() {
                let td_text = decode_basic_file_info_bytes(&td_raw);
                extract_cloud_guids_from_text(&td_text, &mut info);
            }
        }
    }

    Ok(info)
}

pub fn decode_basic_file_info_bytes(raw: &[u8]) -> String {
    if let Some(bom_pos) = raw.windows(2).position(|w| w == [0xFF, 0xFE]) {
        let slice = &raw[bom_pos + 2..];
        let u16s: Vec<u16> = slice
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let text = String::from_utf16_lossy(&u16s);
        if text.contains("Format:") || text.contains("Worksharing:") || text.contains("Build:") {
            return text;
        }
    }

    for offset in [0usize, 1usize] {
        if raw.len() > offset + 2 {
            let u16s: Vec<u16> = raw[offset..]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let text = String::from_utf16_lossy(&u16s);
            if text.contains("Format:")
                || text.contains("Worksharing:")
                || text.contains("Build:")
                || text.contains("Central Model Path:")
            {
                return text;
            }
        }
    }

    String::from_utf8_lossy(raw).into_owned()
}

pub fn parse_basic_file_info_text(text: &str, path: String, file_size_bytes: u64) -> RvtFileInfo {
    let mut kv: HashMap<String, String> = HashMap::new();

    for raw_line in text.lines() {
        let line = raw_line.trim_matches(|c: char| c.is_control() || c.is_whitespace());
        if line.is_empty() {
            continue;
        }
        let cleaned = strip_prefix_before_key(line);
        if let Some((k, v)) = cleaned.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('\0').to_string();
            if !key.is_empty() && !kv.contains_key(&key) {
                kv.insert(key, val);
            }
        }
    }

    let build = kv
        .get("build")
        .or_else(|| kv.get("revit build"))
        .filter(|s| !s.is_empty())
        .cloned();

    let saved_in_year = kv
        .get("format")
        .and_then(|s| parse_year(s))
        .or_else(|| build.as_deref().and_then(parse_year));

    let worksharing_raw = kv
        .get("worksharing")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let mut worksharing = if worksharing_raw.contains("not enabled") || worksharing_raw.is_empty() {
        WorksharingMode::NotEnabled
    } else if worksharing_raw.contains("central") {
        WorksharingMode::Central
    } else if worksharing_raw.contains("local") {
        WorksharingMode::Local
    } else if worksharing_raw.contains("cloud") {
        WorksharingMode::Cloud
    } else {
        WorksharingMode::Unknown
    };

    let central_path = kv
        .get("central model path")
        .filter(|s| !s.is_empty())
        .cloned();

    let mut info = RvtFileInfo {
        path,
        file_size_bytes,
        saved_in_year,
        build,
        worksharing,
        normalized_central: central_path.as_deref().map(normalize_file_path),
        central_path,
        cloud_project_guid: None,
        cloud_model_guid: None,
        username: kv.get("username").filter(|s| !s.is_empty()).cloned(),
        last_save_path: kv.get("last save path").filter(|s| !s.is_empty()).cloned(),
        locale: kv
            .get("locale when saved")
            .filter(|s| !s.is_empty())
            .cloned(),
        all_local_changes_saved: kv.get("all local changes saved to central").map(|v| {
            let l = v.to_ascii_lowercase();
            l == "1" || l == "true" || l == "yes"
        }),
    };

    extract_cloud_guids_from_text(text, &mut info);
    if info.cloud_model_guid.is_some() {
        worksharing = WorksharingMode::Cloud;
        info.worksharing = worksharing;
    }

    if let Some(cp) = &info.central_path {
        let lower = cp.to_ascii_lowercase();
        if lower.starts_with("bim 360://") || lower.starts_with("autodesk docs://") {
            info.worksharing = WorksharingMode::Cloud;
        }
    }

    info
}

pub fn central_identity_from_info<F>(info: &RvtFileInfo, resolve_unc: F) -> Option<CentralIdentity>
where
    F: Fn(&str) -> String,
{
    if let (Some(pg), Some(mg)) = (&info.cloud_project_guid, &info.cloud_model_guid) {
        return Some(CentralIdentity::Cloud {
            project_guid: pg.clone(),
            model_guid: mg.clone(),
        });
    }

    match info.worksharing {
        WorksharingMode::Local | WorksharingMode::Central => {
            let raw_central = info.central_path.as_deref().unwrap_or(&info.path);
            if raw_central.is_empty() {
                return None;
            }
            let unc = resolve_unc(raw_central);
            Some(CentralIdentity::File {
                unc_path: normalize_file_path(&unc),
            })
        }
        WorksharingMode::Cloud => info.central_path.as_ref().map(|cp| CentralIdentity::File {
            unc_path: cp.trim().to_string(),
        }),
        _ => None,
    }
}

fn strip_prefix_before_key(line: &str) -> &str {
    const KNOWN_KEYS: [&str; 9] = [
        "Worksharing:",
        "Username:",
        "Central Model Path:",
        "Revit Build:",
        "Build:",
        "Format:",
        "Last Save Path:",
        "Locale when saved:",
        "All Local Changes Saved To Central:",
    ];
    for key in KNOWN_KEYS {
        if let Some(idx) = line.find(key) {
            return &line[idx..];
        }
    }
    line
}

fn parse_year(s: &str) -> Option<u16> {
    let bytes = s.as_bytes();
    for i in 0..bytes.len().saturating_sub(3) {
        if bytes[i..i + 4].iter().all(|b| b.is_ascii_digit()) {
            if let Ok(year) = s[i..i + 4].parse::<u16>() {
                if (2010..=2035).contains(&year) {
                    return Some(year);
                }
            }
        }
    }
    None
}

fn extract_cloud_guids_from_text(text: &str, info: &mut RvtFileInfo) {
    for (tag, target) in [
        ("CloudProjectGUID", &mut info.cloud_project_guid),
        ("CloudModelGUID", &mut info.cloud_model_guid),
    ] {
        if target.is_none() {
            if let Some(val) = extract_xml_or_kv(text, tag) {
                *target = Some(val);
            }
        }
    }
}

fn extract_xml_or_kv(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    if let Some(start) = text.find(&open) {
        let rest = &text[start + open.len()..];
        if let Some(end) = rest.find(&close) {
            let val = rest[..end].trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    let prefix = format!("{tag}:");
    for line in text.lines() {
        if let Some(idx) = line.find(&prefix) {
            let val = line[idx + prefix.len()..].trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

pub fn normalize_file_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.starts_with("\\\\") {
        let rest = trimmed[2..].replace('/', "\\");
        format!("\\\\{}", rest.trim_end_matches('\\'))
    } else {
        trimmed.replace('/', "\\").trim_end_matches('\\').to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn write_synthetic_rvt(basic_info_utf16_text: &str) -> NamedTempFile {
        let tmp = NamedTempFile::new().unwrap();
        let mut comp = cfb::create(tmp.path()).unwrap();
        let mut stream = comp.create_stream("BasicFileInfo").unwrap();
        stream.write_all(&[0x01, 0x00, 0x00, 0x00, 0xFF, 0xFE]).unwrap();
        for u in basic_info_utf16_text.encode_utf16() {
            stream.write_all(&u.to_le_bytes()).unwrap();
        }
        stream.flush().unwrap();
        tmp
    }

    #[test]
    fn parses_synthetic_workshared_local_rvt() {
        let content = "\
Worksharing: Local\r\n\
Username: alice\r\n\
Central Model Path: \\\\fileserver\\projects\\Tower\\Central.rvt\r\n\
Format: 2024\r\n\
Build: 20240529_1515(x64)\r\n\
Last Save Path: C:\\Users\\alice\\Documents\\Central_alice.rvt\r\n\
Locale when saved: ENU\r\n\
All Local Changes Saved To Central: 1\r\n";

        let tmp = write_synthetic_rvt(content);
        let info = inspect_rvt_file(tmp.path()).unwrap();
        assert_eq!(info.saved_in_year, Some(2024));
        assert_eq!(info.build.as_deref(), Some("20240529_1515(x64)"));
        assert_eq!(info.worksharing, WorksharingMode::Local);
        assert_eq!(
            info.central_path.as_deref(),
            Some(r"\\fileserver\projects\Tower\Central.rvt")
        );
        assert_eq!(info.username.as_deref(), Some("alice"));
        assert_eq!(info.locale.as_deref(), Some("ENU"));
        assert_eq!(info.all_local_changes_saved, Some(true));

        let cid = central_identity_from_info(&info, |p| p.to_string()).unwrap();
        assert_eq!(
            cid,
            CentralIdentity::File {
                unc_path: r"\\fileserver\projects\Tower\Central.rvt".to_string()
            }
        );
    }

    #[test]
    fn parses_cloud_model_guids() {
        let content = "\
Worksharing: Cloud\r\n\
Format: 2026\r\n\
Central Model Path: Autodesk Docs://MyProject/Model.rvt\r\n\
<CloudProjectGUID>11111111-2222-3333-4444-555555555555</CloudProjectGUID>\r\n\
<CloudModelGUID>aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee</CloudModelGUID>\r\n";

        let tmp = write_synthetic_rvt(content);
        let info = inspect_rvt_file(tmp.path()).unwrap();
        assert_eq!(info.saved_in_year, Some(2026));
        assert_eq!(info.worksharing, WorksharingMode::Cloud);
        let cid = central_identity_from_info(&info, |p| p.to_string()).unwrap();
        assert_eq!(
            cid,
            CentralIdentity::Cloud {
                project_guid: "11111111-2222-3333-4444-555555555555".to_string(),
                model_guid: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string(),
            }
        );
    }

    #[test]
    fn parses_real_revit_samples_if_present() {
        for (year, sample) in [
            (
                2024u16,
                r"C:\Program Files\Autodesk\Revit 2024\Samples\BIM_Projekt_Golden_Nugget-Architektur_und_Ingenieurbau.rvt",
            ),
            (
                2026u16,
                r"C:\Program Files\Autodesk\Revit 2026\Samples\BIM_Projekt_Golden_Nugget-Architektur_und_Ingenieurbau.rvt",
            ),
        ] {
            if Path::new(sample).exists() {
                let info = inspect_rvt_file(sample).unwrap();
                assert_eq!(
                    info.saved_in_year,
                    Some(year),
                    "expected year {year} for {sample}, got {:?}",
                    info
                );
            }
        }
    }
}
