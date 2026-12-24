//! Zero-unsafe binary parsers for Windows PE `VS_VERSION_INFO` resources
//! and MS-SHLLINK (`.lnk`) shortcut files.

use std::io::{Read, Seek, SeekFrom};

use super::LnkInfo;

/// Extract `ProductName` and `FileDescription` strings from a PE32 or PE32+
/// binary's `.rsrc` `RT_VERSION` (`VS_VERSION_INFO`) resource using only bounded
/// streaming `Read + Seek` calls and zero `unsafe` code.
///
/// Reads at most a few KB even from multi-hundred-megabyte Electron/Chromium
/// binaries. Returns an empty vector for non-PE, truncated, or resource-less inputs.
pub fn pe_version_names<R: Read + Seek>(reader: &mut R) -> Vec<String> {
    const RT_VERSION: u32 = 16;
    const MAX_SECTIONS: usize = 128;
    const MAX_DIR_ENTRIES: usize = 256;
    const MAX_VERSION_BYTES: usize = 64 * 1024;
    const MAX_LANGUAGES: usize = 4;

    let read_exact_at = |r: &mut R, off: u64, len: usize| -> Option<Vec<u8>> {
        r.seek(SeekFrom::Start(off)).ok()?;
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf).ok()?;
        Some(buf)
    };
    let u16_le = |b: &[u8], o: usize| -> Option<u16> { Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?)) };
    let u32_le = |b: &[u8], o: usize| -> Option<u32> { Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?)) };

    let Some(dos) = read_exact_at(reader, 0, 64) else {
        return Vec::new();
    };
    if &dos[0..2] != b"MZ" {
        return Vec::new();
    }
    let Some(pe_off) = u32_le(&dos, 60).map(u64::from) else {
        return Vec::new();
    };
    let Some(pe_hdr) = read_exact_at(reader, pe_off, 24) else {
        return Vec::new();
    };
    if &pe_hdr[0..4] != b"PE\0\0" {
        return Vec::new();
    }
    let Some(num_sections) = u16_le(&pe_hdr, 6).map(usize::from) else {
        return Vec::new();
    };
    let Some(opt_size) = u16_le(&pe_hdr, 20).map(usize::from) else {
        return Vec::new();
    };
    if num_sections == 0 || num_sections > MAX_SECTIONS || !(120..=4096).contains(&opt_size) {
        return Vec::new();
    }
    let Some(opt_off) = pe_off.checked_add(24) else {
        return Vec::new();
    };
    let Some(opt) = read_exact_at(reader, opt_off, opt_size) else {
        return Vec::new();
    };
    let (num_rva_off, data_dir_off) = match u16_le(&opt, 0) {
        Some(0x010B) => (92usize, 96usize),   // PE32
        Some(0x020B) => (108usize, 112usize), // PE32+
        _ => return Vec::new(),
    };
    if u32_le(&opt, num_rva_off).unwrap_or(0) <= 2 {
        return Vec::new();
    }
    let Some(rsrc_rva) = u32_le(&opt, data_dir_off + 16) else {
        return Vec::new();
    };
    let Some(rsrc_size) = u32_le(&opt, data_dir_off + 20) else {
        return Vec::new();
    };
    if rsrc_rva == 0 || rsrc_size == 0 {
        return Vec::new();
    }

    let Some(sec_table_off) = opt_off.checked_add(opt_size as u64) else {
        return Vec::new();
    };
    let Some(sec_bytes) = read_exact_at(reader, sec_table_off, num_sections * 40) else {
        return Vec::new();
    };
    let mut sections: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(num_sections);
    for chunk in sec_bytes.chunks_exact(40) {
        let Some(vsize) = u32_le(chunk, 8) else { continue };
        let Some(vaddr) = u32_le(chunk, 12) else { continue };
        let Some(rsize) = u32_le(chunk, 16) else { continue };
        let Some(rptr) = u32_le(chunk, 20) else { continue };
        sections.push((vaddr, vsize, rptr, rsize));
    }
    let rva_to_off = |rva: u32| -> Option<u64> {
        for &(vaddr, vsize, rptr, rsize) in &sections {
            let span = rsize.max(vsize);
            if rva >= vaddr {
                let delta = rva - vaddr;
                if delta < span && delta < rsize {
                    return u64::from(rptr).checked_add(u64::from(delta));
                }
            }
        }
        None
    };

    let Some(rsrc_base) = rva_to_off(rsrc_rva) else {
        return Vec::new();
    };
    let read_dir = |r: &mut R, dir_off: u64, id_only: bool| -> Option<Vec<(u32, u32)>> {
        let hdr = read_exact_at(r, dir_off, 16)?;
        let named = u16_le(&hdr, 12)? as usize;
        let by_id = u16_le(&hdr, 14)? as usize;
        let (skip_bytes, count) = if id_only {
            // Skip named entries directly so >256 named resource types never hide RT_VERSION.
            ((named as u64).checked_mul(8)?, by_id.min(MAX_DIR_ENTRIES))
        } else {
            (0u64, named.saturating_add(by_id).min(MAX_DIR_ENTRIES))
        };
        let entries_off = dir_off.checked_add(16)?.checked_add(skip_bytes)?;
        let raw = read_exact_at(r, entries_off, count * 8)?;
        let mut entries = Vec::with_capacity(count);
        for e in raw.chunks_exact(8) {
            entries.push((u32_le(e, 0)?, u32_le(e, 4)?));
        }
        Some(entries)
    };

    // Level 1: resource type == RT_VERSION (16).
    let Some(l1) = read_dir(reader, rsrc_base, true) else {
        return Vec::new();
    };
    let Some(&(_, ver_sub)) = l1
        .iter()
        .find(|&&(id, off)| id == RT_VERSION && (off & 0x8000_0000) != 0)
    else {
        return Vec::new();
    };
    let Some(l2_off) = rsrc_base.checked_add(u64::from(ver_sub & 0x7FFF_FFFF)) else {
        return Vec::new();
    };
    let Some(l2) = read_dir(reader, l2_off, false) else {
        return Vec::new();
    };
    // Level 2: version resource ID (normally 1); walk first subdirectory.
    let Some(&(_, lang_sub)) = l2.iter().find(|&&(_, off)| (off & 0x8000_0000) != 0) else {
        return Vec::new();
    };
    let Some(l3_off) = rsrc_base.checked_add(u64::from(lang_sub & 0x7FFF_FFFF)) else {
        return Vec::new();
    };
    let Some(l3) = read_dir(reader, l3_off, false) else {
        return Vec::new();
    };

    let mut out: Vec<String> = Vec::new();
    for &(_, data_entry_rel) in l3
        .iter()
        .filter(|&&(_, off)| (off & 0x8000_0000) == 0)
        .take(MAX_LANGUAGES)
    {
        let Some(entry_off) = rsrc_base.checked_add(u64::from(data_entry_rel)) else {
            continue;
        };
        let Some(entry) = read_exact_at(reader, entry_off, 16) else {
            continue;
        };
        let (Some(data_rva), Some(data_size)) = (u32_le(&entry, 0), u32_le(&entry, 4)) else {
            continue;
        };
        let len = (data_size as usize).min(MAX_VERSION_BYTES);
        if len < 6 {
            continue;
        }
        let Some(data_off) = rva_to_off(data_rva) else {
            continue;
        };
        let Some(ver_bytes) = read_exact_at(reader, data_off, len) else {
            continue;
        };
        for name in parse_vs_version_info(&ver_bytes) {
            if !out.iter().any(|e| e.eq_ignore_ascii_case(&name)) {
                out.push(name);
            }
        }
    }
    out
}

/// Parse `ProductName` and `FileDescription` from raw `VS_VERSION_INFO` bytes.
pub fn parse_vs_version_info(bytes: &[u8]) -> Vec<String> {
    fn align4(n: usize) -> usize {
        (n + 3) & !3
    }
    fn parse_node(slice: &[u8]) -> Option<(usize, String, u16, u16, usize, usize)> {
        if slice.len() < 6 {
            return None;
        }
        let w_length = u16::from_le_bytes([slice[0], slice[1]]) as usize;
        let w_value_length = u16::from_le_bytes([slice[2], slice[3]]);
        let w_type = u16::from_le_bytes([slice[4], slice[5]]);
        if w_length < 6 || w_length > slice.len() {
            return None;
        }
        let mut pos = 6;
        let mut key_units = Vec::new();
        while pos + 2 <= w_length {
            let u = u16::from_le_bytes([slice[pos], slice[pos + 1]]);
            pos += 2;
            if u == 0 {
                break;
            }
            key_units.push(u);
        }
        let key = String::from_utf16_lossy(&key_units);
        let val_start = align4(pos).min(w_length);
        let val_bytes = usize::from(w_value_length).saturating_mul(if w_type == 1 { 2 } else { 1 });
        let val_end = val_start.saturating_add(val_bytes).min(w_length);
        let children_start = align4(val_end).min(w_length);
        Some((w_length, key, w_value_length, w_type, val_start, children_start))
    }
    fn read_utf16_trimmed(slice: &[u8]) -> Option<String> {
        let mut units = Vec::new();
        for pair in slice.chunks_exact(2) {
            let u = u16::from_le_bytes([pair[0], pair[1]]);
            if u == 0 {
                break;
            }
            units.push(u);
        }
        let s = String::from_utf16_lossy(&units).trim().to_string();
        (!s.is_empty() && !s.chars().any(char::is_control)).then_some(s)
    }

    let mut out: Vec<String> = Vec::new();
    let Some((root_len, root_key, _, _, _, mut pos)) = parse_node(bytes) else {
        return out;
    };
    if root_key != "VS_VERSION_INFO" {
        return out;
    }
    let root = &bytes[..root_len];
    while pos + 6 <= root.len() {
        let Some((len, key, _, _, _, mut sfi_pos)) = parse_node(&root[pos..]) else {
            break;
        };
        let block = &root[pos..pos + len];
        if key == "StringFileInfo" {
            while sfi_pos + 6 <= block.len() {
                let Some((st_len, _, _, _, _, mut st_pos)) = parse_node(&block[sfi_pos..]) else {
                    break;
                };
                let table = &block[sfi_pos..sfi_pos + st_len];
                while st_pos + 6 <= table.len() {
                    let Some((item_len, item_key, val_len, w_type, val_start, _)) = parse_node(&table[st_pos..]) else {
                        break;
                    };
                    if w_type == 1
                        && val_len > 0
                        && matches!(
                            item_key.to_ascii_lowercase().as_str(),
                            "productname" | "filedescription"
                        )
                    {
                        let item = &table[st_pos..st_pos + item_len];
                        let val_end = val_start.saturating_add(usize::from(val_len) * 2).min(item.len());
                        if let Some(val) = read_utf16_trimmed(&item[val_start..val_end])
                            && !out.iter().any(|e| e.eq_ignore_ascii_case(&val))
                        {
                            out.push(val);
                        }
                    }
                    let next = align4(st_pos + item_len);
                    if next <= st_pos {
                        break;
                    }
                    st_pos = next;
                }
                let next = align4(sfi_pos + st_len);
                if next <= sfi_pos {
                    break;
                }
                sfi_pos = next;
            }
        }
        let next = align4(pos + len);
        if next <= pos {
            break;
        }
        pos = next;
    }
    out
}

/// Extract target path and optional command-line arguments from a Windows Shell
/// Link (`.lnk`, MS-SHLLINK) file without COM or Win32 dependencies.
///
/// Reads `LinkInfo` (`LocalBasePathUnicode` + `CommonPathSuffixUnicode`, or
/// ANSI `LocalBasePath` + `CommonPathSuffix`), `StringData` (`RELATIVE_PATH`
/// and `ARGUMENTS` for Squirrel `--processStart` launchers), and
/// `EnvironmentVariableDataBlock` (`0xA0000001`).
pub fn parse_lnk(bytes: &[u8]) -> Option<LnkInfo> {
    const HEADER_SIZE: usize = 0x4C;
    const HAS_LINK_TARGET_ID_LIST: u32 = 1 << 0;
    const HAS_LINK_INFO: u32 = 1 << 1;
    const HAS_NAME: u32 = 1 << 2;
    const HAS_RELATIVE_PATH: u32 = 1 << 3;
    const HAS_WORKING_DIR: u32 = 1 << 4;
    const HAS_ARGUMENTS: u32 = 1 << 5;
    const HAS_ICON_LOCATION: u32 = 1 << 6;
    const IS_UNICODE: u32 = 1 << 7;
    const VOLUME_ID_AND_LOCAL_BASE_PATH: u32 = 1 << 0;
    const ENV_VAR_BLOCK_SIG: u32 = 0xA000_0001;

    let read_u16 = |off: usize| -> Option<u16> {
        let b: [u8; 2] = bytes.get(off..off + 2)?.try_into().ok()?;
        Some(u16::from_le_bytes(b))
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let b: [u8; 4] = bytes.get(off..off + 4)?.try_into().ok()?;
        Some(u32::from_le_bytes(b))
    };
    let read_cstr = |slice: &[u8]| -> Option<String> {
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        let s = String::from_utf8_lossy(&slice[..end]).trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    let read_utf16_cstr = |slice: &[u8]| -> Option<String> {
        let mut units = Vec::new();
        for pair in slice.chunks_exact(2) {
            let u = u16::from_le_bytes([pair[0], pair[1]]);
            if u == 0 {
                break;
            }
            units.push(u);
        }
        let s = String::from_utf16_lossy(&units).trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    let join_local_and_suffix = |base: String, suffix: Option<String>| -> String {
        match suffix {
            Some(suf) if !suf.is_empty() => {
                if base.ends_with(['\\', '/']) || suf.starts_with(['\\', '/']) {
                    format!("{base}{suf}")
                } else {
                    format!("{base}\\{suf}")
                }
            }
            _ => base,
        }
    };

    if bytes.len() < HEADER_SIZE || read_u32(0)? != HEADER_SIZE as u32 {
        return None;
    }
    let flags = read_u32(0x14)?;
    let mut pos = HEADER_SIZE;

    if flags & HAS_LINK_TARGET_ID_LIST != 0 {
        let id_list_len = read_u16(pos)? as usize;
        pos = pos.checked_add(2)?.checked_add(id_list_len)?;
        if pos > bytes.len() {
            return None;
        }
    }

    let mut link_info_target: Option<String> = None;
    let mut link_info_lossy_ansi = false;
    if flags & HAS_LINK_INFO != 0 {
        let info_size = read_u32(pos)? as usize;
        if info_size < 4 {
            return None;
        }
        let info = bytes.get(pos..pos.checked_add(info_size)?)?;
        if info.len() >= 28 {
            let hdr_size = u32::from_le_bytes(info[4..8].try_into().ok()?) as usize;
            let info_flags = u32::from_le_bytes(info[8..12].try_into().ok()?);
            if info_flags & VOLUME_ID_AND_LOCAL_BASE_PATH != 0 {
                if hdr_size >= 0x24
                    && let Some(off_bytes) = info.get(28..32)
                {
                    let off = u32::from_le_bytes(off_bytes.try_into().ok()?) as usize;
                    if off >= hdr_size
                        && let Some(slice) = info.get(off..)
                        && let Some(base) = read_utf16_cstr(slice)
                    {
                        let suffix = info
                            .get(32..36)
                            .and_then(|b| b.try_into().ok())
                            .map(|b| u32::from_le_bytes(b) as usize)
                            .filter(|&o| o >= hdr_size)
                            .and_then(|o| info.get(o..))
                            .and_then(read_utf16_cstr);
                        link_info_target = Some(join_local_and_suffix(base, suffix));
                    }
                }
                if link_info_target.is_none() {
                    let off = u32::from_le_bytes(info[16..20].try_into().ok()?) as usize;
                    if off >= hdr_size
                        && let Some(slice) = info.get(off..)
                        && let Some(base) = read_cstr(slice)
                    {
                        let suffix_off = u32::from_le_bytes(info[24..28].try_into().ok()?) as usize;
                        let suffix = (suffix_off >= hdr_size)
                            .then(|| info.get(suffix_off..).and_then(read_cstr))
                            .flatten();
                        let joined = join_local_and_suffix(base, suffix);
                        // Non-UTF-8 legacy codepage bytes (e.g. GBK/Shift-JIS) decode with U+FFFD;
                        // remember so we prefer a lossless UTF-16LE EnvironmentVariableDataBlock if present.
                        link_info_lossy_ansi = joined.contains('\u{FFFD}');
                        link_info_target = Some(joined);
                    }
                }
            }
        }
        pos = pos.checked_add(info_size)?;
    }

    // Read StringData sections (each is u16 char count + chars). Keep both
    // RELATIVE_PATH (fallback target) and ARGUMENTS (e.g. Squirrel --processStart).
    let unicode = flags & IS_UNICODE != 0;
    let mut relative_path: Option<String> = None;
    let mut arguments: Option<String> = None;
    for flag in [
        HAS_NAME,
        HAS_RELATIVE_PATH,
        HAS_WORKING_DIR,
        HAS_ARGUMENTS,
        HAS_ICON_LOCATION,
    ] {
        if flags & flag != 0 {
            let Some(count) = read_u16(pos).map(usize::from) else {
                break;
            };
            let Some(byte_len) = count.checked_mul(if unicode { 2 } else { 1 }) else {
                break;
            };
            let Some(data_start) = pos.checked_add(2) else {
                break;
            };
            let Some(data_end) = data_start.checked_add(byte_len) else {
                break;
            };
            if data_end > bytes.len() {
                // If LinkInfo already gave a valid target, tolerate truncated trailing StringData.
                if link_info_target.is_some() {
                    break;
                }
                return None;
            }
            if flag == HAS_RELATIVE_PATH || flag == HAS_ARGUMENTS {
                let raw = &bytes[data_start..data_end];
                let s = if unicode {
                    let units: Vec<u16> = raw.chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect();
                    String::from_utf16_lossy(&units).trim().to_string()
                } else {
                    String::from_utf8_lossy(raw).trim().to_string()
                };
                if !s.is_empty() {
                    if flag == HAS_RELATIVE_PATH {
                        relative_path = Some(s);
                    } else {
                        arguments = Some(s);
                    }
                }
            }
            pos = data_end;
        }
    }

    let mut env_target: Option<String> = None;
    let mut env_target_utf16 = false;
    if link_info_target.is_none() || link_info_lossy_ansi {
        // Scan ExtraData blocks for EnvironmentVariableDataBlock (788 bytes: 8 header + 260 ANSI + 520 UTF-16).
        while pos + 4 <= bytes.len() {
            let Some(block_size) = read_u32(pos).map(|v| v as usize) else {
                break;
            };
            if block_size < 4 {
                break;
            }
            let Some(end) = pos.checked_add(block_size) else {
                break;
            };
            let Some(block) = bytes.get(pos..end) else {
                break;
            };
            if block.len() >= 8 {
                let sig = u32::from_le_bytes(block[4..8].try_into().ok()?);
                if sig == ENV_VAR_BLOCK_SIG && block.len() >= 8 + 260 {
                    if block.len() >= 8 + 260 + 2
                        && let Some(s) = read_utf16_cstr(&block[8 + 260..])
                    {
                        env_target = Some(s);
                        env_target_utf16 = true;
                        break;
                    }
                    if let Some(s) = read_cstr(&block[8..8 + 260]) {
                        env_target = Some(s);
                        break;
                    }
                }
            }
            pos = end;
        }
    }

    let target = if link_info_lossy_ansi && env_target_utf16 {
        env_target.or(link_info_target)
    } else {
        link_info_target.or(env_target).or(relative_path)
    }?;
    Some(LnkInfo { target, arguments })
}

/// Convenience wrapper returning only the target path from a `.lnk` file.
pub fn parse_lnk_target(bytes: &[u8]) -> Option<String> {
    parse_lnk(bytes).map(|info| info.target)
}

pub(super) fn is_reserved_dos_device_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim().to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}
