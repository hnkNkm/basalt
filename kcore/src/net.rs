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
