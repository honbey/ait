/// Mask a sensitive string by keeping `prefix_len` leading chars and
/// `suffix_len` trailing chars, replacing the middle with `******`.
///
/// The whole value is hidden unless there is room for that many characters of
/// it: the mask itself is six of them, so a value that cannot spare six is
/// better off hidden entirely than written back longer than it arrived and
/// with almost nothing actually concealed.
pub fn mask_sensitive_value(value: &str, prefix_len: usize, suffix_len: usize) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= prefix_len + suffix_len + 6 {
        "******".to_string()
    } else {
        let prefix: String = chars[..prefix_len].iter().collect();
        let suffix: String = chars[chars.len() - suffix_len..].iter().collect();
        format!("{}******{}", prefix, suffix)
    }
}

/// Mask an API key: keep the first 6 and last 3 chars.
pub fn mask_api_key(key: &str) -> String {
    mask_sensitive_value(key, 6, 3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_ascii_key() {
        assert_eq!(mask_api_key("sk-abc1234567890xyz"), "sk-abc******xyz");
    }

    #[test]
    fn mask_multibyte_key_does_not_panic() {
        // 9 x 2 chars: long enough that part of it survives the mask. Slicing
        // has to happen on char boundaries, not byte offsets.
        let key = "密钥密钥密钥密钥密钥密钥密钥密钥密钥";
        let masked = mask_api_key(key);
        assert_eq!(masked, "密钥密钥密钥******钥密钥");
    }

    #[test]
    fn mask_short_key() {
        assert_eq!(mask_api_key("sk-abcd"), "******");
    }

    #[test]
    fn mask_empty_key() {
        assert_eq!(mask_api_key(""), "******");
    }

    #[test]
    fn mask_sensitive_value_prefix_suffix() {
        assert_eq!(mask_sensitive_value("138001380001234", 3, 2), "138******34");
    }

    /// The mask is itself six characters, so a value that cannot spare six is
    /// hidden whole rather than rendered longer than it came in and barely
    /// concealed - an eleven-digit phone number was the case that prompted it.
    #[test]
    fn mask_sensitive_value_needs_room_for_the_mask() {
        // Exactly prefix + suffix + 6: nothing left worth hiding.
        assert_eq!(mask_sensitive_value("01234567890", 3, 2), "******");
        // One more than that, and showing the ends is worth it.
        assert_eq!(mask_sensitive_value("012345678901", 3, 2), "012******01");
    }

    #[test]
    fn mask_sensitive_value_too_short() {
        assert_eq!(mask_sensitive_value("abc", 3, 2), "******");
    }

    #[test]
    fn mask_sensitive_value_zero_parts() {
        assert_eq!(mask_sensitive_value("abcdef", 0, 0), "******");
    }
}
