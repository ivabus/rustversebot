/// Auto-detect ZZZ server from UID (first 2 digits).
///
/// | Prefix | Server       |
/// |--------|-------------|
/// | 10     | prod_gf_us  |
/// | 13     | prod_gf_jp  |
/// | 15     | prod_gf_eu  |
/// | 17     | prod_gf_sg  |
pub fn detect_server(uid: &str) -> Option<&'static str> {
    if !uid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match uid.get(..2)? {
        "10" => Some("prod_gf_us"),
        "13" => Some("prod_gf_jp"),
        "15" => Some("prod_gf_eu"),
        "17" => Some("prod_gf_sg"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn malformed_uids_are_rejected_without_panicking() {
        for uid in ["", "1", "1я", "15я", "🎮"] {
            assert_eq!(super::detect_server(uid), None);
        }
        assert_eq!(super::detect_server("150000001"), Some("prod_gf_eu"));
    }
}
