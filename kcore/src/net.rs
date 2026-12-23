//! Big-endian byte helpers and ones'-complement checksums used by the IPv4,
//! UDP and ARP paths.

// ---------------------------------------------------------------------------
// Checksums and byte helpers
// ---------------------------------------------------------------------------

pub fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

pub fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

pub fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}

pub fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}

/// Add `data` (big-endian 16-bit words, an odd last byte padded with 0) to a
/// ones'-complement running sum.
pub fn csum_add(mut sum: u32, data: &[u8]) -> u32 {
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    sum
}

pub fn csum_fold(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

/// UDP checksum over the pseudo header and `udp` (header + payload, with the
/// checksum field as it stands). A received datagram is valid when the result
/// is 0xffff; for a sent one the field is zero and the result complemented.
pub fn udp_sum(src: u32, dst: u32, udp: &[u8]) -> u16 {
    let mut s = 0u32;
    s += src >> 16;
    s += src & 0xffff;
    s += dst >> 16;
    s += dst & 0xffff;
    s += 17;
    s += udp.len() as u32;
    csum_fold(csum_add(s, udp))
}

/// TCP checksum over the pseudo header (protocol 6) and `tcp` (header +
/// payload, with the checksum field as it stands). A received segment is
/// valid when the result is 0xffff; for a sent one the field is zero and the
/// result complemented.
pub fn tcp_sum(src: u32, dst: u32, tcp: &[u8]) -> u16 {
    let mut s = 0u32;
    s += src >> 16;
    s += src & 0xffff;
    s += dst >> 16;
    s += dst & 0xffff;
    s += 6;
    s += tcp.len() as u32;
    csum_fold(csum_add(s, tcp))
}

// ---------------------------------------------------------------------------
// TCP RTT estimation / adaptive RTO (pure integer math, ticks at 100 Hz)
// ---------------------------------------------------------------------------

/// Initial RTO before any RTT sample: 300 ms (30 ticks at 100 Hz).
pub const TCP_RTO_INITIAL_TICKS: u32 = 30;
/// Minimum adaptive RTO: 100 ms (10 ticks).
pub const TCP_RTO_MIN_TICKS: u32 = 10;
/// Maximum RTO / retransmission backoff cap: 4 s (400 ticks).
pub const TCP_RTO_MAX_TICKS: u32 = 400;

/// Fixed-point RTT estimator (RFC 6298 style) with values in 1/8 tick units:
/// `SRTT` and `RTTVAR` stay scaled by 8, and the effective RTO in ticks is
/// `SRTT + max(1 tick, 4*RTTVAR)` clamped to `[100 ms, 4 s]`. Callers ignore
/// retransmitted segments (Karn) and call [`RttState::update`] only for
/// unambiguous samples. Zero-initialized storage is not a valid state; use
/// [`RttState::new`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RttState {
    pub srtt_x8: u32,
    pub rttvar_x8: u32,
    pub rto_ticks: u32,
    pub have_sample: bool,
}

impl Default for RttState {
    fn default() -> Self {
        Self::new()
    }
}

impl RttState {
    /// Fresh estimator: no sample yet, 300 ms initial RTO.
    pub const fn new() -> Self {
        RttState {
            srtt_x8: 0,
            rttvar_x8: 0,
            rto_ticks: TCP_RTO_INITIAL_TICKS,
            have_sample: false,
        }
    }

    /// Fold one RTT sample (ticks) into the EWMA and recompute the RTO.
    pub fn update(&mut self, sample_ticks: u32) {
        let r_x8 = sample_ticks.saturating_mul(8);
        if !self.have_sample {
            self.have_sample = true;
            self.srtt_x8 = r_x8;
            self.rttvar_x8 = r_x8 / 2;
        } else {
            let diff = self.srtt_x8.abs_diff(r_x8);
            self.rttvar_x8 = (self.rttvar_x8.saturating_mul(3) + diff) / 4;
            self.srtt_x8 = (self.srtt_x8.saturating_mul(7) + r_x8) / 8;
        }
        let srtt_ticks = self.srtt_x8 / 8;
        let four_var_ticks = (self.rttvar_x8.saturating_mul(4)) / 8;
        let rto = srtt_ticks.saturating_add(four_var_ticks.max(1));
        self.rto_ticks = rto.clamp(TCP_RTO_MIN_TICKS, TCP_RTO_MAX_TICKS);
    }
}

/// Exponential backoff for retransmission `retries` (1 = first retransmit):
/// `rto_ticks << min(retries, 3)`, capped at 4 s and never below 100 ms.
pub fn tcp_backoff_ticks(rto_ticks: u32, retries: u8) -> u32 {
    let base = rto_ticks.clamp(TCP_RTO_MIN_TICKS, TCP_RTO_MAX_TICKS);
    let shift = retries.min(3) as u32;
    base.saturating_mul(1u32 << shift).min(TCP_RTO_MAX_TICKS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn big_endian_helpers() {
        let mut b = [0u8; 8];
        put16(&mut b, 0, 0x1234);
        put32(&mut b, 2, 0x89ab_cdef);
        assert_eq!(&b, &[0x12, 0x34, 0x89, 0xab, 0xcd, 0xef, 0, 0]);
        assert_eq!(be16(&b, 0), 0x1234);
        assert_eq!(be32(&b, 2), 0x89ab_cdef);
    }

    #[test]
    fn rfc1071_checksum_example_and_odd_length() {
        // RFC 1071 §3 example: 00 01 f2 03 f4 f5 f6 f7 -> checksum 220d.
        let data = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(csum_fold(csum_add(0, &data)), 0xddf2);
        assert_eq!(!csum_fold(csum_add(0, &data)), 0x220d);
        // Odd last byte is padded high: 0x01 -> 0x0100.
        assert_eq!(csum_fold(csum_add(0, &[0x01])), 0x0100);
        assert_eq!(csum_fold(0x1_0000), 1);
    }

    #[test]
    fn tcp_checksum_known_packets_and_options() {
        // SYN with MSS option (24-byte header): 192.0.2.1:12345 ->
        // 198.51.100.7:80, seq 0x12345678, window 4096, MSS 1460.
        // Expected 0x02b5 from an independent Python one's-complement
        // calculation over the pseudo header and segment.
        let src = u32::from_be_bytes([192, 0, 2, 1]);
        let dst = u32::from_be_bytes([198, 51, 100, 7]);
        let mut seg = [0u8; 24];
        put16(&mut seg, 0, 12345);
        put16(&mut seg, 2, 80);
        put32(&mut seg, 4, 0x1234_5678);
        put32(&mut seg, 8, 0);
        seg[12] = 6 << 4;
        seg[13] = 0x02; // SYN
        put16(&mut seg, 14, 4096);
        seg[20..24].copy_from_slice(&[2, 4, 0x05, 0xb4]);
        let c = !tcp_sum(src, dst, &seg);
        assert_eq!(c, 0x02b5);
        put16(&mut seg, 16, c);
        assert_eq!(tcp_sum(src, dst, &seg), 0xffff);

        // Odd payload length with no options: 49152 -> 80, PSH|ACK,
        // payload "abc"; expected 0x3ad8.
        let mut odd = [0u8; 23];
        put16(&mut odd, 0, 49152);
        put16(&mut odd, 2, 80);
        put32(&mut odd, 4, 1);
        put32(&mut odd, 8, 1);
        odd[12] = 5 << 4;
        odd[13] = 0x18; // PSH|ACK
        put16(&mut odd, 14, 1024);
        odd[20..23].copy_from_slice(b"abc");
        let c2 = !tcp_sum(src, dst, &odd);
        assert_eq!(c2, 0x3ad8);
        put16(&mut odd, 16, c2);
        assert_eq!(tcp_sum(src, dst, &odd), 0xffff);
    }

    #[test]
    fn rtt_estimator_ewma_bounds_and_karn_driven_backoff() {
        let mut r = RttState::new();
        assert_eq!(r.rto_ticks, TCP_RTO_INITIAL_TICKS);
        assert_eq!(TCP_RTO_INITIAL_TICKS, 30);
        // First sample: SRTT=R, RTTVAR=R/2, RTO=R+4*RTTVAR=3R.
        r.update(4);
        assert_eq!(r.srtt_x8, 32);
        assert_eq!(r.rttvar_x8, 16);
        assert_eq!(r.rto_ticks, 12);
        // A fresh zero-tick loopback sample clamps to the 100 ms minimum.
        let mut z = RttState::new();
        z.update(0);
        assert_eq!(z.rto_ticks, TCP_RTO_MIN_TICKS);
        // Variance from the zero sample after the 4-tick sample raises RTO.
        r.update(0);
        assert_eq!(r.rto_ticks, 13);
        // Repeated 10-tick samples converge to SRTT + 1 tick granularity.
        let mut c = RttState::new();
        for _ in 0..40 {
            c.update(10);
        }
        assert_eq!(c.rto_ticks, 11);
        // A large erratic sample raises the RTO but never beyond 4 s.
        let mut h = RttState::new();
        h.update(10);
        h.update(5000);
        assert_eq!(h.rto_ticks, TCP_RTO_MAX_TICKS);
        assert!(h.rttvar_x8 > 0);
        // Retransmission backoff (1 = first retransmit) with a 4 s cap.
        assert_eq!(tcp_backoff_ticks(30, 0), 30);
        assert_eq!(tcp_backoff_ticks(30, 1), 60);
        assert_eq!(tcp_backoff_ticks(30, 2), 120);
        assert_eq!(tcp_backoff_ticks(30, 3), 240);
        assert_eq!(tcp_backoff_ticks(400, 1), 400);
        assert_eq!(tcp_backoff_ticks(10, 3), 80);
        assert_eq!(tcp_backoff_ticks(0, 1), 20);
    }

    #[test]
    fn udp_checksum_known_packet() {
        // Hand-built packet: 192.0.2.1:12345 -> 198.51.100.7:7, payload
        // "hello-basalt". The checksum was computed independently with a
        // Python one's-complement implementation over the pseudo header and
        // UDP datagram (see the Step-2 report): expected 0x5d13.
        let src = u32::from_be_bytes([192, 0, 2, 1]);
        let dst = u32::from_be_bytes([198, 51, 100, 7]);
        let payload = b"hello-basalt";
        let mut udp = [0u8; 8 + 12];
        let ulen = udp.len();
        put16(&mut udp, 0, 12345);
        put16(&mut udp, 2, 7);
        put16(&mut udp, 4, ulen as u16);
        put16(&mut udp, 6, 0);
        udp[8..].copy_from_slice(payload);

        let c = !udp_sum(src, dst, &udp);
        assert_eq!(c, 0x5d13);
        put16(&mut udp, 6, c);
        assert_eq!(udp_sum(src, dst, &udp), 0xffff);
    }
}
