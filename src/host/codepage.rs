//! B128: a cmd.exe host writes in its console code page, not UTF-8.

use encoding_rs::*;

/// The encoding named by what `chcp` printed, in any language. `None` for
/// UTF-8 and for pages `encoding_rs` lacks (the western OEM ones).
pub fn from_chcp(output: &str) -> Option<&'static Encoding> {
    let page = output
        .split(|c: char| !c.is_ascii_digit())
        .rfind(|s| !s.is_empty())?;
    Some(match page {
        "866" => IBM866,
        "874" => WINDOWS_874,
        "932" => SHIFT_JIS,
        "936" => GBK,
        "949" => EUC_KR,
        "950" => BIG5,
        "1250" => WINDOWS_1250,
        "1251" => WINDOWS_1251,
        "1252" => WINDOWS_1252,
        "1253" => WINDOWS_1253,
        "1254" => WINDOWS_1254,
        "1255" => WINDOWS_1255,
        "1256" => WINDOWS_1256,
        "1257" => WINDOWS_1257,
        "1258" => WINDOWS_1258,
        _ => return None,
    })
}

/// Output as text. Valid UTF-8 is kept: a host also passes files through as
/// they are. `cut` marks output that may end inside a character.
pub fn decode(bytes: &[u8], encoding: Option<&'static Encoding>, cut: bool) -> String {
    let utf8 = match std::str::from_utf8(bytes) {
        Ok(_) => true,
        // `error_len` is `None` only for a character missing its end.
        Err(e) => cut && e.error_len().is_none(),
    };
    match encoding {
        Some(encoding) if !utf8 => encoding.decode_without_bom_handling(bytes).0.into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CP950: &[u8] = &[0xA4, 0xA4, 0xA4, 0xE5];

    #[test]
    fn chcp_names_the_encoding() {
        assert_eq!(
            from_chcp("使用中的字碼頁: 950\r\n"),
            Some(encoding_rs::BIG5)
        );
        assert_eq!(
            from_chcp("Aktive Codepage: 1252.\r\n"),
            Some(encoding_rs::WINDOWS_1252)
        );
        assert_eq!(from_chcp("Active code page: 65001"), None);
        assert_eq!(from_chcp("Active code page: 437"), None);
        assert_eq!(from_chcp(""), None);
    }

    #[test]
    fn decode_uses_the_code_page_only_for_non_utf8() {
        let big5 = Some(encoding_rs::BIG5);
        assert_eq!(decode(CP950, big5, false), "中文");
        assert_eq!(decode("中文".as_bytes(), big5, false), "中文");
        assert_eq!(decode(&"中文".as_bytes()[..5], big5, true), "中\u{FFFD}");
        assert_eq!(decode(CP950, None, false), String::from_utf8_lossy(CP950));
    }
}
