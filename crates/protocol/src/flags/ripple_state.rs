//! Ledger entry flags for RippleState (trust line) objects.

/// This trust line counts toward the low account's reserve.
pub const LSF_LOW_RESERVE: u32 = 0x0001_0000;

/// This trust line counts toward the high account's reserve.
pub const LSF_HIGH_RESERVE: u32 = 0x0002_0000;

/// Low account has authorized the high account to hold its IOUs.
pub const LSF_LOW_AUTH: u32 = 0x0004_0000;

/// High account has authorized the low account to hold its IOUs.
pub const LSF_HIGH_AUTH: u32 = 0x0008_0000;

/// Low account has set No Ripple on this trust line.
pub const LSF_LOW_NO_RIPPLE: u32 = 0x0010_0000;

/// High account has set No Ripple on this trust line.
pub const LSF_HIGH_NO_RIPPLE: u32 = 0x0020_0000;

/// Low account has frozen this trust line.
pub const LSF_LOW_FREEZE: u32 = 0x0040_0000;

/// High account has frozen this trust line.
pub const LSF_HIGH_FREEZE: u32 = 0x0080_0000;

/// This trust line connects to an automated market maker.
pub const LSF_AMM_NODE: u32 = 0x0100_0000;

/// Low account has set Deep Freeze on this trust line.
pub const LSF_LOW_DEEP_FREEZE: u32 = 0x0200_0000;

/// High account has set Deep Freeze on this trust line.
pub const LSF_HIGH_DEEP_FREEZE: u32 = 0x0400_0000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ripple_state_flags_match_xrpld_2_6_2_ledger_formats() {
        assert_eq!(LSF_LOW_RESERVE, 1 << 16);
        assert_eq!(LSF_HIGH_RESERVE, 1 << 17);
        assert_eq!(LSF_LOW_AUTH, 1 << 18);
        assert_eq!(LSF_HIGH_AUTH, 1 << 19);
        assert_eq!(LSF_LOW_NO_RIPPLE, 1 << 20);
        assert_eq!(LSF_HIGH_NO_RIPPLE, 1 << 21);
        assert_eq!(LSF_LOW_FREEZE, 1 << 22);
        assert_eq!(LSF_HIGH_FREEZE, 1 << 23);
        assert_eq!(LSF_AMM_NODE, 1 << 24);
        assert_eq!(LSF_LOW_DEEP_FREEZE, 1 << 25);
        assert_eq!(LSF_HIGH_DEEP_FREEZE, 1 << 26);
    }
}
