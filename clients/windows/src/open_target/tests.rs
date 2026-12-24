#[cfg(test)]
use std::io::Cursor;

use super::*;

fn build_version_node(
    key: &str,
    value_utf16: Option<&str>,
    value_binary: Option<&[u8]>,
    children: &[Vec<u8>],
) -> Vec<u8> {
    let mut buf = vec![0u8; 6];
    for u in key.encode_utf16().chain(std::iter::once(0)) {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
    let (w_val_len, w_type) = match (value_utf16, value_binary) {
        (Some(v), _) => {
            let units: Vec<u16> = v.encode_utf16().chain(std::iter::once(0)).collect();
            for u in &units {
                buf.extend_from_slice(&u.to_le_bytes());
            }
            (units.len() as u16, 1u16)
        }
        (None, Some(raw)) => {
            buf.extend_from_slice(raw);
            (raw.len() as u16, 0u16)
        }
        (None, None) => (0u16, 0u16),
    };
    for child in children {
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
        buf.extend_from_slice(child);
    }
    let w_len = buf.len() as u16;
    buf[0..2].copy_from_slice(&w_len.to_le_bytes());
    buf[2..4].copy_from_slice(&w_val_len.to_le_bytes());
    buf[4..6].copy_from_slice(&w_type.to_le_bytes());
    buf
}

fn build_synthetic_pe(pe64: bool, product: &str, desc: &str) -> Vec<u8> {
    // Include a realistic 52-byte VS_FIXEDFILEINFO payload and a VarFileInfo sibling
    // before StringFileInfo, matching real Windows `.exe` version resources.
    let fixed_info = [0xBDu8, 0x04, 0xEF, 0xFE];
    let mut fixed = vec![0u8; 52];
    fixed[0..4].copy_from_slice(&fixed_info);
    let var_fi = build_version_node("VarFileInfo", None, None, &[]);
    let s_prod = build_version_node("ProductName", Some(product), None, &[]);
    let s_desc = build_version_node("FileDescription", Some(desc), None, &[]);
    let st = build_version_node("040904b0", None, None, &[s_prod, s_desc]);
    let sfi = build_version_node("StringFileInfo", None, None, &[st]);
    let ver_blob = build_version_node("VS_VERSION_INFO", None, Some(&fixed), &[var_fi, sfi]);

    // Layout:
    // 0x000: DOS header (64 bytes, e_lfanew = 0x80)
    // 0x080: PE signature (4) + COFF (20) + Optional (pe64: 240, pe32: 224) + 1 section (40)
    // 0x200: .rsrc section raw bytes (RVA = 0x1000)
    let rsrc_rva: u32 = 0x1000;
    let rsrc_raw: u32 = 0x200;
    let mut rsrc = Vec::new();
    // L1 dir at 0x00 (16 + 8 = 24 bytes): type 16 -> subdir 0x18
    rsrc.extend_from_slice(&[0u8; 12]);
    rsrc.extend_from_slice(&0u16.to_le_bytes()); // named
    rsrc.extend_from_slice(&1u16.to_le_bytes()); // by id
    rsrc.extend_from_slice(&16u32.to_le_bytes()); // RT_VERSION
    rsrc.extend_from_slice(&(0x8000_0000u32 | 24u32).to_le_bytes());
    // L2 dir at 24 (24 bytes): id 1 -> subdir 48
    rsrc.extend_from_slice(&[0u8; 12]);
    rsrc.extend_from_slice(&0u16.to_le_bytes());
    rsrc.extend_from_slice(&1u16.to_le_bytes());
    rsrc.extend_from_slice(&1u32.to_le_bytes());
    rsrc.extend_from_slice(&(0x8000_0000u32 | 48u32).to_le_bytes());
    // L3 dir at 48 (24 bytes): lang 0x0409 -> data entry 72
    rsrc.extend_from_slice(&[0u8; 12]);
    rsrc.extend_from_slice(&0u16.to_le_bytes());
    rsrc.extend_from_slice(&1u16.to_le_bytes());
    rsrc.extend_from_slice(&0x0409u32.to_le_bytes());
    rsrc.extend_from_slice(&72u32.to_le_bytes());
    // DataEntry at 72 (16 bytes): data starts at 88
    let blob_rel = 88u32;
    rsrc.extend_from_slice(&(rsrc_rva + blob_rel).to_le_bytes());
    rsrc.extend_from_slice(&(ver_blob.len() as u32).to_le_bytes());
    rsrc.extend_from_slice(&0u32.to_le_bytes());
    rsrc.extend_from_slice(&0u32.to_le_bytes());
    rsrc.extend_from_slice(&ver_blob);

    let mut pe = vec![0u8; rsrc_raw as usize + rsrc.len()];
    pe[0..2].copy_from_slice(b"MZ");
    pe[60..64].copy_from_slice(&0x80u32.to_le_bytes());
    let p = 0x80usize;
    pe[p..p + 4].copy_from_slice(b"PE\0\0");
    pe[p + 6..p + 8].copy_from_slice(&1u16.to_le_bytes()); // 1 section
    let opt_size: u16 = if pe64 { 240 } else { 224 };
    pe[p + 20..p + 22].copy_from_slice(&opt_size.to_le_bytes());
    let opt = p + 24;
    pe[opt..opt + 2].copy_from_slice(&(if pe64 { 0x020Bu16 } else { 0x010Bu16 }).to_le_bytes());
    let (rva_cnt_off, dd_off) = if pe64 { (108, 112) } else { (92, 96) };
    pe[opt + rva_cnt_off..opt + rva_cnt_off + 4].copy_from_slice(&16u32.to_le_bytes());
    pe[opt + dd_off + 16..opt + dd_off + 20].copy_from_slice(&rsrc_rva.to_le_bytes());
    pe[opt + dd_off + 20..opt + dd_off + 24].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
    let sec = opt + opt_size as usize;
    pe[sec..sec + 5].copy_from_slice(b".rsrc");
    pe[sec + 8..sec + 12].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
    pe[sec + 12..sec + 16].copy_from_slice(&rsrc_rva.to_le_bytes());
    pe[sec + 16..sec + 20].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
    pe[sec + 20..sec + 24].copy_from_slice(&rsrc_raw.to_le_bytes());
    pe[rsrc_raw as usize..].copy_from_slice(&rsrc);
    pe
}

#[test]
fn validates_urls_and_refuses_bad_schemes() {
    assert_eq!(
        validate_link("https://example.com/docs").unwrap(),
        Some("https://example.com/docs".into())
    );
    assert_eq!(
        validate_link("https://[::1]:8443/path").unwrap(),
        Some("https://[::1]:8443/path".into())
    );
    assert_eq!(
        validate_link("mailto:jev@example.com?subject=Hi&body=Hello").unwrap(),
        Some("mailto:jev@example.com?subject=Hi&body=Hello".into())
    );
    assert_eq!(validate_link("file:///C:/Windows/win.ini"), Err("open_scheme_refused"));
    assert_eq!(validate_link("javascript:alert(1)"), Err("open_scheme_refused"));
    assert_eq!(validate_link("ms-msdt:/id"), Err("open_scheme_refused"));
    assert_eq!(validate_link("https://user:pass@example.com"), Err("open_invalid_url"));
    assert_eq!(validate_link("https://example.com/%0a"), Err("open_invalid_url"));
    assert_eq!(validate_link("https://example.com:0/"), Err("open_invalid_url"));
    assert_eq!(
        validate_link("mailto:jev@example.com?attach=/etc/passwd"),
        Err("open_invalid_url")
    );
    assert_eq!(validate_link(r"C:\ProgramData\Freefall\Documents").unwrap(), None);
}

#[test]
fn resolves_folders_and_app_names() {
    let home = Path::new("/tmp/home");
    assert_eq!(
        resolve("Downloads", home, &|p| p == Path::new("/tmp/home/Downloads")).unwrap(),
        OpenTarget::Folder(PathBuf::from("/tmp/home/Downloads"))
    );
    assert_eq!(
        resolve("WPS Office", home, &|_| false).unwrap(),
        OpenTarget::App("WPS Office".into())
    );
    assert!(resolve("cmd.exe /c dir & calc", home, &|_| false).is_err());
    assert!(resolve("~/../Windows", home, &|_| true).is_err());
    assert!(resolve("%COMSPEC%", home, &|_| false).is_err());
    assert!(resolve("foo^bar", home, &|_| false).is_err());
}

#[test]
fn open_never_runs_an_uninstaller_it_was_not_asked_for() {
    assert!(shortcut_allowed("Zoom", "zoom"));
    assert!(shortcut_allowed("Zoom Workplace", "zoom"));
    assert!(!shortcut_allowed("Uninstall Zoom", "zoom"));
    assert!(!shortcut_allowed("Zoom Uninstaller", "zoom"));
    assert!(!shortcut_allowed("卸载 微信", "微信"));
    assert!(shortcut_allowed("Uninstall Zoom", "uninstall zoom"));
}

#[test]
fn parses_registry_default_browser_and_app_paths_commands() {
    let env = |k: &str| match k {
        "ProgramFiles" => Some(r"C:\Program Files".into()),
        "LOCALAPPDATA" => Some(r"C:\Apps\Local".into()),
        _ => None,
    };
    assert_eq!(
        parse_command_exe(r#""C:\Apps\360Chrome\Chrome\Application\360chrome.exe" -- "%1""#, &env).as_deref(),
        Some(r"C:\Apps\360Chrome\Chrome\Application\360chrome.exe")
    );
    // Unquoted path containing spaces before `.exe`.
    assert_eq!(
        parse_command_exe(r"C:\Program Files\Quark Browser\quark.exe --url %1", &env).as_deref(),
        Some(r"C:\Program Files\Quark Browser\quark.exe")
    );
    // Environment variable expansion.
    assert_eq!(
        parse_command_exe(r#""%ProgramFiles%\Mozilla Firefox\firefox.exe" -osint -url "%1""#, &env).as_deref(),
        Some(r"C:\Program Files\Mozilla Firefox\firefox.exe")
    );
    // Shell/script proxy commands and unknown env vars are refused.
    assert_eq!(parse_command_exe(r#"cmd.exe /c start "%1""#, &env), None);
    assert_eq!(parse_command_exe(r#""%UNKNOWN%\browser.exe" "%1""#, &env), None);
    assert!(is_generic_browser_request("browser"));
    assert!(is_generic_browser_request("Default Browser"));
    assert!(is_generic_browser_request("浏览器"));
    assert!(!is_generic_browser_request("Google Chrome"));
}

#[test]
fn parses_lnk_target_and_squirrel_process_start_arguments() {
    // ShellLink with LinkInfo (`Update.exe`) + Unicode StringData ARGUMENTS (`--processStart Discord.exe`).
    let path = b"C:\\Apps\\Discord\\Update.exe\0";
    let args_wide: Vec<u16> = "--processStart Discord.exe".encode_utf16().collect();
    let mut lnk = vec![0u8; 0x4C];
    lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
    // HAS_LINK_INFO (1<<1) | HAS_ARGUMENTS (1<<5) | IS_UNICODE (1<<7)
    lnk[0x14..0x18].copy_from_slice(&((1u32 << 1) | (1u32 << 5) | (1u32 << 7)).to_le_bytes());
    let info_hdr = 0x1Cu32;
    let info_size = info_hdr + path.len() as u32;
    lnk.extend_from_slice(&info_size.to_le_bytes());
    lnk.extend_from_slice(&info_hdr.to_le_bytes());
    lnk.extend_from_slice(&1u32.to_le_bytes());
    lnk.extend_from_slice(&0u32.to_le_bytes());
    lnk.extend_from_slice(&info_hdr.to_le_bytes());
    lnk.extend_from_slice(&0u32.to_le_bytes());
    lnk.extend_from_slice(&0u32.to_le_bytes());
    lnk.extend_from_slice(path);
    lnk.extend_from_slice(&(args_wide.len() as u16).to_le_bytes());
    for u in args_wide {
        lnk.extend_from_slice(&u.to_le_bytes());
    }

    let parsed = parse_lnk(&lnk).expect("parsed lnk");
    assert_eq!(parsed.target, r"C:\Apps\Discord\Update.exe");
    assert_eq!(parsed.arguments.as_deref(), Some("--processStart Discord.exe"));

    let cands = running_exe_candidates("Discord", Some(&parsed), None);
    assert!(
        cands.iter().any(|c| c.eq_ignore_ascii_case("Discord.exe")),
        "Squirrel --processStart exe extracted: {cands:?}"
    );
    assert!(
        !cands.iter().any(|c| c.eq_ignore_ascii_case("Update.exe")),
        "Update.exe proxy excluded: {cands:?}"
    );
}

#[test]
fn parse_lnk_handles_env_block_suffix_relative_path_and_malformed_input() {
    // EnvironmentVariableDataBlock (UTF-16 target).
    let mut env_lnk = vec![0u8; 0x4C];
    env_lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
    let mut block = vec![0u8; 788];
    block[0..4].copy_from_slice(&788u32.to_le_bytes());
    block[4..8].copy_from_slice(&0xA000_0001u32.to_le_bytes());
    let wide: Vec<u16> = r"%ProgramFiles%\Tencent\QQBrowser\QQBrowser.exe"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    for (i, u) in wide.iter().enumerate() {
        block[8 + 260 + i * 2..8 + 260 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
    }
    env_lnk.extend_from_slice(&block);
    env_lnk.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        parse_lnk_target(&env_lnk).as_deref(),
        Some(r"%ProgramFiles%\Tencent\QQBrowser\QQBrowser.exe")
    );

    // LocalBasePath + CommonPathSuffix concatenated cleanly.
    let base = b"C:\\Program Files\\MyApp\0";
    let suffix = b"bin\\myapp.exe\0";
    let mut split_lnk = vec![0u8; 0x4C];
    split_lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
    split_lnk[0x14..0x18].copy_from_slice(&(1u32 << 1).to_le_bytes());
    let info_hdr = 0x1Cu32;
    let info_size = info_hdr + base.len() as u32 + suffix.len() as u32;
    split_lnk.extend_from_slice(&info_size.to_le_bytes());
    split_lnk.extend_from_slice(&info_hdr.to_le_bytes());
    split_lnk.extend_from_slice(&1u32.to_le_bytes());
    split_lnk.extend_from_slice(&0u32.to_le_bytes());
    split_lnk.extend_from_slice(&info_hdr.to_le_bytes());
    split_lnk.extend_from_slice(&0u32.to_le_bytes());
    split_lnk.extend_from_slice(&(info_hdr + base.len() as u32).to_le_bytes());
    split_lnk.extend_from_slice(base);
    split_lnk.extend_from_slice(suffix);
    assert_eq!(
        parse_lnk_target(&split_lnk).as_deref(),
        Some(r"C:\Program Files\MyApp\bin\myapp.exe")
    );

    // RelativePath fallback with truncated trailing ExtraData.
    let mut rel_lnk = vec![0u8; 0x4C];
    rel_lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
    rel_lnk[0x14..0x18].copy_from_slice(&((1u32 << 3) | (1u32 << 7)).to_le_bytes());
    let rel_wide: Vec<u16> = r"..\..\Apps\WeChat\WeChat.exe".encode_utf16().collect();
    rel_lnk.extend_from_slice(&(rel_wide.len() as u16).to_le_bytes());
    for u in rel_wide {
        rel_lnk.extend_from_slice(&u.to_le_bytes());
    }
    rel_lnk.extend_from_slice(&9999u32.to_le_bytes());
    assert_eq!(
        parse_lnk_target(&rel_lnk).as_deref(),
        Some(r"..\..\Apps\WeChat\WeChat.exe")
    );

    // Non-lnk or malformed LinkInfoSize < 4 returns None safely.
    assert_eq!(parse_lnk_target(b"not a shortcut"), None);
    let mut bad_info = vec![0u8; 0x4C];
    bad_info[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
    bad_info[0x14..0x18].copy_from_slice(&(1u32 << 1).to_le_bytes());
    bad_info.extend_from_slice(&2u32.to_le_bytes());
    assert_eq!(parse_lnk_target(&bad_info), None);
}

#[test]
fn same_install_root_catches_launchers_without_conflating_suites_or_os_dirs() {
    // WPS Office launcher -> versioned office6\wps.exe (strict descendant).
    assert!(same_install_root(
        r"C:\Apps\Kingsoft\WPS Office\ksolaunch.exe",
        r"C:\Apps\Kingsoft\WPS Office\12.1.0.17147\office6\wps.exe"
    ));
    // WPS Office launcher colocated inside office6\ alongside wps.exe.
    assert!(same_install_root(
        r"C:\Apps\Kingsoft\WPS Office\12.1\office6\ksolaunch.exe",
        r"C:\Apps\Kingsoft\WPS Office\12.1\office6\wps.exe"
    ));
    // DingTalk launcher -> nested current\DingTalk.exe.
    assert!(same_install_root(
        r"C:\Program Files (x86)\DingDing\DingtalkLauncher.exe",
        r"C:\Program Files (x86)\DingDing\main\current\DingTalk.exe"
    ));
    // LibreOffice soffice.exe -> soffice.bin (same stem).
    assert!(same_install_root(
        r"C:\Program Files\LibreOffice\program\soffice.exe",
        r"C:\Program Files\LibreOffice\program\soffice.bin"
    ));
    // Sibling suite apps in the same directory MUST NOT match each other.
    assert!(!same_install_root(
        r"C:\Program Files\Microsoft Office\root\Office16\EXCEL.EXE",
        r"C:\Program Files\Microsoft Office\root\Office16\WINWORD.EXE"
    ));
    // Shared OS / container directories MUST NEVER match.
    assert!(!same_install_root(
        r"C:\Windows\System32\calc.exe",
        r"C:\Windows\System32\notepad.exe"
    ));
    assert!(!same_install_root(
        r"C:\Program Files\launcher.exe",
        r"C:\Program Files\OtherApp\other.exe"
    ));
    assert!(!same_install_root(
        r"C:\Apps\Kingsoft\WPS Office\ksolaunch.exe",
        r"C:\Apps\Kingsoft\WPS Office\cmd.exe"
    ));
}

#[test]
fn pe_version_names_reads_pe32_and_pe64_safely() {
    let pe64 = build_synthetic_pe(true, "WPS Office", "WPS Writer");
    let names64 = pe_version_names(&mut Cursor::new(&pe64));
    assert_eq!(names64, vec!["WPS Office".to_string(), "WPS Writer".to_string()]);

    let pe32 = build_synthetic_pe(false, "360安全浏览器", "360 Secure Browser");
    let names32 = pe_version_names(&mut Cursor::new(&pe32));
    assert_eq!(
        names32,
        vec!["360安全浏览器".to_string(), "360 Secure Browser".to_string()]
    );

    assert!(pe_version_names(&mut Cursor::new(b"not a pe")).is_empty());
    assert!(pe_version_names(&mut Cursor::new(&pe64[..100])).is_empty());

    // Display-name matcher accepts exact, compact, and word-prefix matches,
    // while refusing generic Windows OS umbrella strings.
    assert!(display_name_matches("WPS Office", "WPS Office"));
    assert!(display_name_matches("WPS Office", "WPSOffice"));
    assert!(display_name_matches("WPS Office", "WPS"));
    assert!(display_name_matches("360安全浏览器", "360安全浏览器"));
    assert!(!display_name_matches(
        "Microsoft® Windows® Operating System",
        "Microsoft"
    ));
    assert!(!display_name_matches("Microsoft® Windows® Operating System", "Windows"));
}

#[test]
fn pick_shortcut_ranks_exact_compact_and_unambiguous_fuzzy_and_blocks_uninstallers() {
    let entries = vec![
        ("Uninstall WPS Office".to_string(), "u.lnk"),
        ("WPS Office".to_string(), "wps.lnk"),
        ("WPS Spreadsheets".to_string(), "et.lnk"),
        ("360安全浏览器".to_string(), "360.lnk"),
        ("Quark Browser".to_string(), "quark.lnk"),
    ];
    assert_eq!(pick_shortcut(&entries, "WPS Office").map(|(_, p)| p), Some("wps.lnk"));
    assert_eq!(pick_shortcut(&entries, "WPSOffice").map(|(_, p)| p), Some("wps.lnk"));
    // Ambiguous fuzzy (`WPS Office` and `WPS Spreadsheets` both contain `wps`): returns None.
    assert_eq!(pick_shortcut(&entries, "WPS"), None);
    // Unambiguous fuzzy match succeeds.
    assert_eq!(pick_shortcut(&entries, "Quark").map(|(_, p)| p), Some("quark.lnk"));
    assert_eq!(pick_shortcut(&entries, "360安全").map(|(_, p)| p), Some("360.lnk"));
    // Uninstaller never selected unless asked.
    assert_eq!(pick_shortcut(&[("Uninstall Zoom".to_string(), "u.lnk")], "Zoom"), None);
}

#[test]
fn round1_to_round3_security_parser_and_ambiguity_edge_cases() {
    let env = |_: &str| None;
    // UNC shares, NT device prefixes, relative paths, and traversal are rejected.
    assert_eq!(parse_command_exe(r#""\\attacker\share\browser.exe" "%1""#, &env), None);
    assert_eq!(parse_command_exe(r#""\\?\C:\Apps\browser.exe" "%1""#, &env), None);
    assert_eq!(parse_command_exe(r#"browser.exe "%1""#, &env), None);
    assert_eq!(parse_command_exe(r#""C:\Apps\..\Windows\evil.exe" "%1""#, &env), None);

    // DOS reserved device names and trailing dots are refused by resolve().
    let home = Path::new("/tmp/home");
    for bad in ["CON", "nul", "NUL.exe", "COM1", "LPT9", "Notepad."] {
        assert!(resolve(bad, home, &|_| false).is_err(), "{bad} must be refused");
    }

    // Quote-aware Squirrel --processStart ignores flags inside quoted values.
    assert_eq!(
        squirrel_process_start(r#"--note="--processStart Fake.exe" --processStart "My App.exe""#).as_deref(),
        Some("My App.exe")
    );
    assert_eq!(
        squirrel_process_start(r#"--processStart="Slack.exe" --silent"#).as_deref(),
        Some("Slack.exe")
    );

    // Install-root matching skips uninstallers/crash reporters and invalid drive roots.
    assert!(!same_install_root(
        r"C:\Apps\Kingsoft\WPS Office\ksolaunch.exe",
        r"C:\Apps\Kingsoft\WPS Office\12.1\uninst.exe"
    ));
    assert!(!same_install_root(
        r"C:\Apps\Kingsoft\WPS Office\ksolaunch.exe",
        r"C:\Apps\Kingsoft\WPS Office\12.1\crashpad_handler.exe"
    ));
    assert!(!same_install_root(
        r"1:\Apps\MyApp\launcher.exe",
        r"1:\Apps\MyApp\sub\app.exe"
    ));
    assert!(!same_install_root(
        r"\\server\share\MyApp\launcher.exe",
        r"\\server\share\MyApp\sub\app.exe"
    ));

    // Lossy ANSI LinkInfo (invalid UTF-8 GBK bytes) yields to lossless UTF-16LE EnvDataBlock.
    let mut gbk_path = b"C:\\Apps\\".to_vec();
    gbk_path.extend_from_slice(&[0xCC, 0xDA, 0xD1, 0xB6]); // GBK bytes
    gbk_path.extend_from_slice(b"\\app.exe\0");
    let mut lnk = vec![0u8; 0x4C];
    lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
    lnk[0x14..0x18].copy_from_slice(&(1u32 << 1).to_le_bytes());
    let info_hdr = 0x1Cu32;
    let info_size = info_hdr + gbk_path.len() as u32;
    lnk.extend_from_slice(&info_size.to_le_bytes());
    lnk.extend_from_slice(&info_hdr.to_le_bytes());
    lnk.extend_from_slice(&1u32.to_le_bytes());
    lnk.extend_from_slice(&0u32.to_le_bytes());
    lnk.extend_from_slice(&info_hdr.to_le_bytes());
    lnk.extend_from_slice(&0u32.to_le_bytes());
    lnk.extend_from_slice(&0u32.to_le_bytes());
    lnk.extend_from_slice(&gbk_path);
    let mut env_block = vec![0u8; 788];
    env_block[0..4].copy_from_slice(&788u32.to_le_bytes());
    env_block[4..8].copy_from_slice(&0xA000_0001u32.to_le_bytes());
    let wide: Vec<u16> = r"C:\Apps\腾讯\app.exe"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    for (i, u) in wide.iter().enumerate() {
        env_block[8 + 260 + i * 2..8 + 260 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
    }
    lnk.extend_from_slice(&env_block);
    lnk.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(parse_lnk_target(&lnk).as_deref(), Some(r"C:\Apps\腾讯\app.exe"));

    // PE with e_lfanew = u32::MAX never overflows or panics.
    let mut bad_pe = vec![0u8; 128];
    bad_pe[0..2].copy_from_slice(b"MZ");
    bad_pe[60..64].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(pe_version_names(&mut Cursor::new(&bad_pe)).is_empty());

    // PE with >256 named Level-1 resource entries before RT_VERSION still locates RT_VERSION.
    let mut pe_many_named = build_synthetic_pe(true, "Quark", "Quark Browser");
    let rsrc_raw = 0x200usize;
    let orig_rsrc = pe_many_named[rsrc_raw..].to_vec();
    let named_count: u16 = 300;
    let shift: u32 = u32::from(named_count) * 8;
    let mut new_rsrc = Vec::new();
    // Rebuild L1 header: 300 named entries + 1 ID entry (RT_VERSION).
    new_rsrc.extend_from_slice(&[0u8; 12]);
    new_rsrc.extend_from_slice(&named_count.to_le_bytes());
    new_rsrc.extend_from_slice(&1u16.to_le_bytes());
    for i in 0..u32::from(named_count) {
        new_rsrc.extend_from_slice(&(0x8000_0000u32 | i).to_le_bytes());
        new_rsrc.extend_from_slice(&0u32.to_le_bytes());
    }
    // RT_VERSION entry pointing to shifted L2 directory.
    new_rsrc.extend_from_slice(&16u32.to_le_bytes());
    new_rsrc.extend_from_slice(&(0x8000_0000u32 | (24u32 + shift)).to_le_bytes());
    // Append L2, L3, DataEntry, blob with shifted relative offsets.
    let mut tail = orig_rsrc[24..].to_vec();
    // L2 entry offset (at tail[20..24]) points to L3 (48 + shift).
    tail[20..24].copy_from_slice(&(0x8000_0000u32 | (48u32 + shift)).to_le_bytes());
    // L3 entry offset (at tail[44..48]) points to DataEntry (72 + shift).
    tail[44..48].copy_from_slice(&(72u32 + shift).to_le_bytes());
    // DataEntry OffsetToData RVA (at tail[48..52]) = 0x1000 + 88 + shift.
    tail[48..52].copy_from_slice(&(0x1000u32 + 88u32 + shift).to_le_bytes());
    new_rsrc.extend_from_slice(&tail);
    pe_many_named.truncate(rsrc_raw);
    pe_many_named.extend_from_slice(&new_rsrc);
    let new_len = new_rsrc.len() as u32;
    // Patch OptionalHeader rsrc_size & .rsrc section sizes.
    let opt = 0x80 + 24;
    pe_many_named[opt + 112 + 20..opt + 112 + 24].copy_from_slice(&new_len.to_le_bytes());
    let sec = opt + 240;
    pe_many_named[sec + 8..sec + 12].copy_from_slice(&new_len.to_le_bytes());
    pe_many_named[sec + 16..sec + 20].copy_from_slice(&new_len.to_le_bytes());
    assert_eq!(
        pe_version_names(&mut Cursor::new(&pe_many_named)),
        vec!["Quark".to_string(), "Quark Browser".to_string()]
    );

    // DisplayNameMatch distinguishes Exact vs Prefix cleanly.
    assert_eq!(
        display_name_match_kind("WPS Office", "WPSOffice"),
        Some(DisplayNameMatch::Exact)
    );
    assert_eq!(
        display_name_match_kind("WPS Office", "WPS"),
        Some(DisplayNameMatch::Prefix)
    );
}

#[test]
fn windows_settings_allowlist_drives_file_search_and_app_aliases() {
    let home = Path::new(r"C:\Profile");
    // Allowlisted settings pages resolve to SystemUri without weakening raw URI blocking.
    assert_eq!(
        resolve("Bluetooth settings", home, &|_| false),
        Ok(OpenTarget::SystemUri("ms-settings:bluetooth".into()))
    );
    assert_eq!(
        resolve("Wi-Fi settings", home, &|_| false),
        Ok(OpenTarget::SystemUri("ms-settings:network-wifi".into()))
    );
    assert_eq!(
        resolve("This PC", home, &|_| false),
        Ok(OpenTarget::SystemUri("shell:MyComputerFolder".into()))
    );
    assert_eq!(
        resolve("Recycle Bin", home, &|_| false),
        Ok(OpenTarget::SystemUri("shell:RecycleBinFolder".into()))
    );
    // Arbitrary URI schemes remain strictly blocked.
    assert_eq!(
        resolve("ms-msdt:evil", home, &|_| false),
        Err("open_scheme_refused".into())
    );
    assert_eq!(
        resolve("file:///C:/Windows", home, &|_| false),
        Err("open_scheme_refused".into())
    );

    // Drive letters and Chinese known folders.
    assert_eq!(
        resolve("D drive", home, &|p| p == Path::new(r"D:\")),
        Ok(OpenTarget::Folder(PathBuf::from(r"D:\")))
    );
    assert_eq!(
        resolve("桌面", home, &|p| p == home.join("Desktop")),
        Ok(OpenTarget::Folder(home.join("Desktop")))
    );
    assert_eq!(builtin_windows_app("Task Manager"), Some("taskmgr.exe"));
    assert_eq!(builtin_windows_app("任务管理器"), Some("taskmgr.exe"));

    // Local file search sanitization & percent-encoded Explorer search URI.
    assert_eq!(
        resolve("findfile 季度报告 2026", home, &|_| false),
        Ok(OpenTarget::FileSearch("季度报告 2026".into()))
    );
    assert_eq!(
        resolve("findfile Q4-report.pdf", home, &|_| false),
        Ok(OpenTarget::FileSearch("Q4-report.pdf".into()))
    );
    assert!(resolve("findfile foo;whoami", home, &|_| false).is_err());
    assert!(resolve("findfile foo|bar", home, &|_| false).is_err());
    assert!(resolve("findfile -exit", home, &|_| false).is_err());
    assert!(resolve("findfile /s", home, &|_| false).is_err());
    assert!(resolve("findfile report -config evil.ini", home, &|_| false).is_err());
    let uri = explorer_search_uri("Q4 report & notes", Some(home));
    assert!(uri.starts_with("search-ms:"));
    assert!(uri.contains("Q4%20report%20%26%20notes"));
    assert!(!uri.contains(' '));

    // Bounded built-in file search on a temp tree.
    let tmp = std::env::temp_dir().join(format!("freefall-findfile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("sub")).unwrap();
    std::fs::write(tmp.join("sub").join("Budget_Q4.xlsx"), b"x").unwrap();
    let hits = builtin_file_search("budget_q4", std::slice::from_ref(&tmp), 3, 200, 5);
    assert_eq!(hits.len(), 1);
    assert!(hits[0].ends_with("Budget_Q4.xlsx"));
    let _ = std::fs::remove_dir_all(&tmp);

    // User app_aliases.json parsing: supports both target->[aliases] and alias->target, blocks traversal/schemes.
    let raw = r#"{
        "WPS Office": ["wps文档", "金山文档"],
        "威信": "WeChat",
        "evil": "ms-msdt:id",
        "bad": "..\\cmd.exe"
    }"#;
    let aliases = parse_app_aliases_json(raw);
    assert_eq!(resolve_app_alias("wps文档", &aliases).as_deref(), Some("WPS Office"));
    assert_eq!(resolve_app_alias("威信", &aliases).as_deref(), Some("WeChat"));
    assert_eq!(resolve_app_alias("evil", &aliases), None);
    assert_eq!(resolve_app_alias("bad", &aliases), None);
}

#[test]
fn localized_app_aliases_flow_through_dynamic_discovery_and_respect_private_mode() {
    // Cross-lingual queries expand outside Private mode and stay literal inside Private mode.
    let chrome_queries = discovery_queries("谷歌浏览器", true);
    assert_eq!(chrome_queries, vec!["谷歌浏览器", "Google Chrome", "chrome"]);
    assert_eq!(discovery_queries("谷歌浏览器", false), vec!["谷歌浏览器"]);

    // Shortcut picking resolves English `.lnk` stems from Chinese spoken names.
    let entries = vec![
        ("Google Chrome".to_string(), r"C:\Apps\Shortcuts\Google Chrome.lnk"),
        ("WPS Office".to_string(), r"C:\Apps\Shortcuts\WPS Office.lnk"),
        ("WPS网盘".to_string(), r"C:\Apps\Shortcuts\WPS网盘.lnk"),
        ("WeChat".to_string(), r"C:\Apps\Shortcuts\WeChat.lnk"),
    ];
    assert_eq!(
        pick_shortcut_any(&entries, &chrome_queries).map(|(s, _)| s),
        Some("Google Chrome".to_string())
    );
    // Exact alias ("WPS Office") also disambiguates multiple WPS shortcuts.
    let wps_queries = discovery_queries("WPS", true);
    assert_eq!(
        pick_shortcut_any(&entries, &wps_queries).map(|(s, _)| s),
        Some("WPS Office".to_string())
    );
    let wechat_queries = discovery_queries("微信", true);
    assert_eq!(
        pick_shortcut_any(&entries, &wechat_queries).map(|(s, _)| s),
        Some("WeChat".to_string())
    );
    // Uninstalled apps still return None rather than fabricating a hit.
    let missing_queries = discovery_queries("火狐浏览器", true);
    assert_eq!(pick_shortcut_any(&entries, &missing_queries), None);

    // Running-window candidates include executable stems & built-in mappings for aliases.
    let chrome_exes = running_exe_candidates_for_queries(&chrome_queries, None, None);
    assert!(chrome_exes.iter().any(|e| e.eq_ignore_ascii_case("chrome")));
    let edge_queries = discovery_queries("微软浏览器", true);
    let edge_exes = running_exe_candidates_for_queries(&edge_queries, None, None);
    assert!(edge_exes.iter().any(|e| e.eq_ignore_ascii_case("msedge.exe")));
    assert_eq!(
        edge_queries.iter().find_map(|q| builtin_windows_app(q)),
        Some("msedge.exe")
    );
}
