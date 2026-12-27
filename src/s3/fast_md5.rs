//! Pure-Rust RFC 1321 MD5 streaming hasher (`27-3`).
//!
//! Zero C/FFI dependencies. On `x86_64`, uses 1-cycle ALU scheduling without slow 3-op LEA
//! (`~706 MB/s` P-core / `~500 MB/s` E-core); non-`x86_64` targets use portable scalar Rust.

#[cfg(not(target_arch = "x86_64"))]
const K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

#[cfg(target_arch = "x86_64")]
#[inline]
fn compress_block(st: &mut [u32; 4], blk: &[u8; 64]) {
    let (mut a, mut b, mut c, mut d) = (st[0], st[1], st[2], st[3]);
    let ptr = blk.as_ptr();
    unsafe {
        core::arch::asm!(
            "mov {t1:e}, [{p}]",
            "add {a:e}, {t1:e}",
            "add {a:e}, -0x28955b88",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+4];  xor {t2:e}, {d:e}; and {t2:e}, {b:e}; xor {t2:e}, {d:e}; add {a:e}, {t2:e}; rol {a:e}, 7;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x173848aa",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+8];  xor {t2:e}, {c:e}; and {t2:e}, {a:e}; xor {t2:e}, {c:e}; add {d:e}, {t2:e}; rol {d:e}, 12; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e},  0x242070db",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+12]; xor {t2:e}, {b:e}; and {t2:e}, {d:e}; xor {t2:e}, {b:e}; add {c:e}, {t2:e}; rol {c:e}, 17; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x3e423112",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+16]; xor {t2:e}, {a:e}; and {t2:e}, {c:e}; xor {t2:e}, {a:e}; add {b:e}, {t2:e}; rol {b:e}, 22; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e}, -0x0a83f051",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+20]; xor {t2:e}, {d:e}; and {t2:e}, {b:e}; xor {t2:e}, {d:e}; add {a:e}, {t2:e}; rol {a:e}, 7;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e},  0x4787c62a",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+24]; xor {t2:e}, {c:e}; and {t2:e}, {a:e}; xor {t2:e}, {c:e}; add {d:e}, {t2:e}; rol {d:e}, 12; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e}, -0x57cfb9ed",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+28]; xor {t2:e}, {b:e}; and {t2:e}, {d:e}; xor {t2:e}, {b:e}; add {c:e}, {t2:e}; rol {c:e}, 17; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x02b96aff",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+32]; xor {t2:e}, {a:e}; and {t2:e}, {c:e}; xor {t2:e}, {a:e}; add {b:e}, {t2:e}; rol {b:e}, 22; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e},  0x698098d8",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+36]; xor {t2:e}, {d:e}; and {t2:e}, {b:e}; xor {t2:e}, {d:e}; add {a:e}, {t2:e}; rol {a:e}, 7;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x74bb0851",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+40]; xor {t2:e}, {c:e}; and {t2:e}, {a:e}; xor {t2:e}, {c:e}; add {d:e}, {t2:e}; rol {d:e}, 12; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e}, -0x0000a44f",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+44]; xor {t2:e}, {b:e}; and {t2:e}, {d:e}; xor {t2:e}, {b:e}; add {c:e}, {t2:e}; rol {c:e}, 17; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x76a32842",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+48]; xor {t2:e}, {a:e}; and {t2:e}, {c:e}; xor {t2:e}, {a:e}; add {b:e}, {t2:e}; rol {b:e}, 22; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e},  0x6b901122",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+52]; xor {t2:e}, {d:e}; and {t2:e}, {b:e}; xor {t2:e}, {d:e}; add {a:e}, {t2:e}; rol {a:e}, 7;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x02678e6d",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+56]; xor {t2:e}, {c:e}; and {t2:e}, {a:e}; xor {t2:e}, {c:e}; add {d:e}, {t2:e}; rol {d:e}, 12; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e}, -0x5986bc72",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+60]; xor {t2:e}, {b:e}; and {t2:e}, {d:e}; xor {t2:e}, {b:e}; add {c:e}, {t2:e}; rol {c:e}, 17; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e},  0x49b40821",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+4];  xor {t2:e}, {a:e}; and {t2:e}, {c:e}; xor {t2:e}, {a:e}; add {b:e}, {t2:e}; rol {b:e}, 22; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e}, -0x09e1da9e",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+24]; xor {t2:e}, {c:e}; and {t2:e}, {d:e}; xor {t2:e}, {c:e}; add {a:e}, {t2:e}; rol {a:e}, 5;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x3fbf4cc0",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+44]; xor {t2:e}, {b:e}; and {t2:e}, {c:e}; xor {t2:e}, {b:e}; add {d:e}, {t2:e}; rol {d:e}, 9;  add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e},  0x265e5a51",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+0];  xor {t2:e}, {a:e}; and {t2:e}, {b:e}; xor {t2:e}, {a:e}; add {c:e}, {t2:e}; rol {c:e}, 14; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x16493856",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+20]; xor {t2:e}, {d:e}; and {t2:e}, {a:e}; xor {t2:e}, {d:e}; add {b:e}, {t2:e}; rol {b:e}, 20; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e}, -0x29d0efa3",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+40]; xor {t2:e}, {c:e}; and {t2:e}, {d:e}; xor {t2:e}, {c:e}; add {a:e}, {t2:e}; rol {a:e}, 5;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e},  0x02441453",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+60]; xor {t2:e}, {b:e}; and {t2:e}, {c:e}; xor {t2:e}, {b:e}; add {d:e}, {t2:e}; rol {d:e}, 9;  add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e}, -0x275e197f",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+16]; xor {t2:e}, {a:e}; and {t2:e}, {b:e}; xor {t2:e}, {a:e}; add {c:e}, {t2:e}; rol {c:e}, 14; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x182c0438",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+36]; xor {t2:e}, {d:e}; and {t2:e}, {a:e}; xor {t2:e}, {d:e}; add {b:e}, {t2:e}; rol {b:e}, 20; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e},  0x21e1cde6",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+56]; xor {t2:e}, {c:e}; and {t2:e}, {d:e}; xor {t2:e}, {c:e}; add {a:e}, {t2:e}; rol {a:e}, 5;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x3cc8f82a",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+12]; xor {t2:e}, {b:e}; and {t2:e}, {c:e}; xor {t2:e}, {b:e}; add {d:e}, {t2:e}; rol {d:e}, 9;  add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e}, -0x0b2af279",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+32]; xor {t2:e}, {a:e}; and {t2:e}, {b:e}; xor {t2:e}, {a:e}; add {c:e}, {t2:e}; rol {c:e}, 14; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e},  0x455a14ed",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+52]; xor {t2:e}, {d:e}; and {t2:e}, {a:e}; xor {t2:e}, {d:e}; add {b:e}, {t2:e}; rol {b:e}, 20; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e}, -0x561c16fb",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+8];  xor {t2:e}, {c:e}; and {t2:e}, {d:e}; xor {t2:e}, {c:e}; add {a:e}, {t2:e}; rol {a:e}, 5;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x03105c08",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+28]; xor {t2:e}, {b:e}; and {t2:e}, {c:e}; xor {t2:e}, {b:e}; add {d:e}, {t2:e}; rol {d:e}, 9;  add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e},  0x676f02d9",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+48]; xor {t2:e}, {a:e}; and {t2:e}, {b:e}; xor {t2:e}, {a:e}; add {c:e}, {t2:e}; rol {c:e}, 14; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x72d5b376",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+20]; xor {t2:e}, {d:e}; and {t2:e}, {a:e}; xor {t2:e}, {d:e}; add {b:e}, {t2:e}; rol {b:e}, 20; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e}, -0x0005c6be",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+32]; xor {t2:e}, {d:e}; xor {t2:e}, {b:e}; add {a:e}, {t2:e}; rol {a:e}, 4;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x788e097f",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+44]; xor {t2:e}, {c:e}; xor {t2:e}, {a:e}; add {d:e}, {t2:e}; rol {d:e}, 11; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e},  0x6d9d6122",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+56]; xor {t2:e}, {b:e}; xor {t2:e}, {d:e}; add {c:e}, {t2:e}; rol {c:e}, 16; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x021ac7f4",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+4];  xor {t2:e}, {a:e}; xor {t2:e}, {c:e}; add {b:e}, {t2:e}; rol {b:e}, 23; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e}, -0x5b4115bc",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+16]; xor {t2:e}, {d:e}; xor {t2:e}, {b:e}; add {a:e}, {t2:e}; rol {a:e}, 4;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e},  0x4bdecfa9",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+28]; xor {t2:e}, {c:e}; xor {t2:e}, {a:e}; add {d:e}, {t2:e}; rol {d:e}, 11; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e}, -0x0944b4a0",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+40]; xor {t2:e}, {b:e}; xor {t2:e}, {d:e}; add {c:e}, {t2:e}; rol {c:e}, 16; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x41404390",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+52]; xor {t2:e}, {a:e}; xor {t2:e}, {c:e}; add {b:e}, {t2:e}; rol {b:e}, 23; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e},  0x289b7ec6",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+0];  xor {t2:e}, {d:e}; xor {t2:e}, {b:e}; add {a:e}, {t2:e}; rol {a:e}, 4;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x155ed806",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+12]; xor {t2:e}, {c:e}; xor {t2:e}, {a:e}; add {d:e}, {t2:e}; rol {d:e}, 11; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e}, -0x2b10cf7b",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+24]; xor {t2:e}, {b:e}; xor {t2:e}, {d:e}; add {c:e}, {t2:e}; rol {c:e}, 16; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e},  0x04881d05",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+36]; xor {t2:e}, {a:e}; xor {t2:e}, {c:e}; add {b:e}, {t2:e}; rol {b:e}, 23; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e}, -0x262b2fc7",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+48]; xor {t2:e}, {d:e}; xor {t2:e}, {b:e}; add {a:e}, {t2:e}; rol {a:e}, 4;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x1924661b",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+60]; xor {t2:e}, {c:e}; xor {t2:e}, {a:e}; add {d:e}, {t2:e}; rol {d:e}, 11; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e},  0x1fa27cf8",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+8];  xor {t2:e}, {b:e}; xor {t2:e}, {d:e}; add {c:e}, {t2:e}; rol {c:e}, 16; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x3b53a99b",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+0];  xor {t2:e}, {a:e}; xor {t2:e}, {c:e}; add {b:e}, {t2:e}; rol {b:e}, 23; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e}, -0x0bd6ddbc",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+28]; not {t2:e}; or {t2:e}, {b:e}; xor {t2:e}, {c:e}; add {a:e}, {t2:e}; rol {a:e}, 6;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e},  0x432aff97",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+56]; not {t2:e}; or {t2:e}, {a:e}; xor {t2:e}, {b:e}; add {d:e}, {t2:e}; rol {d:e}, 10; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e}, -0x546bdc59",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+20]; not {t2:e}; or {t2:e}, {d:e}; xor {t2:e}, {a:e}; add {c:e}, {t2:e}; rol {c:e}, 15; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x036c5fc7",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+48]; not {t2:e}; or {t2:e}, {c:e}; xor {t2:e}, {d:e}; add {b:e}, {t2:e}; rol {b:e}, 21; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e},  0x655b59c3",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+12]; not {t2:e}; or {t2:e}, {b:e}; xor {t2:e}, {c:e}; add {a:e}, {t2:e}; rol {a:e}, 6;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x70f3336e",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+40]; not {t2:e}; or {t2:e}, {a:e}; xor {t2:e}, {b:e}; add {d:e}, {t2:e}; rol {d:e}, 10; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e}, -0x00100b83",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+4];  not {t2:e}; or {t2:e}, {d:e}; xor {t2:e}, {a:e}; add {c:e}, {t2:e}; rol {c:e}, 15; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x7a7ba22f",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+32]; not {t2:e}; or {t2:e}, {c:e}; xor {t2:e}, {d:e}; add {b:e}, {t2:e}; rol {b:e}, 21; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e},  0x6fa87e4f",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+60]; not {t2:e}; or {t2:e}, {b:e}; xor {t2:e}, {c:e}; add {a:e}, {t2:e}; rol {a:e}, 6;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x01d31920",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+24]; not {t2:e}; or {t2:e}, {a:e}; xor {t2:e}, {b:e}; add {d:e}, {t2:e}; rol {d:e}, 10; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e}, -0x5cfebcec",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+52]; not {t2:e}; or {t2:e}, {d:e}; xor {t2:e}, {a:e}; add {c:e}, {t2:e}; rol {c:e}, 15; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e},  0x4e0811a1",
            "mov {t2:e}, {a:e}; mov {t1:e}, [{p}+16]; not {t2:e}; or {t2:e}, {c:e}; xor {t2:e}, {d:e}; add {b:e}, {t2:e}; rol {b:e}, 21; add {a:e}, {t1:e}; add {b:e}, {c:e}; add {a:e}, -0x08ac817e",
            "mov {t2:e}, {d:e}; mov {t1:e}, [{p}+44]; not {t2:e}; or {t2:e}, {b:e}; xor {t2:e}, {c:e}; add {a:e}, {t2:e}; rol {a:e}, 6;  add {d:e}, {t1:e}; add {a:e}, {b:e}; add {d:e}, -0x42c50dcb",
            "mov {t2:e}, {c:e}; mov {t1:e}, [{p}+8];  not {t2:e}; or {t2:e}, {a:e}; xor {t2:e}, {b:e}; add {d:e}, {t2:e}; rol {d:e}, 10; add {c:e}, {t1:e}; add {d:e}, {a:e}; add {c:e},  0x2ad7d2bb",
            "mov {t2:e}, {b:e}; mov {t1:e}, [{p}+36]; not {t2:e}; or {t2:e}, {d:e}; xor {t2:e}, {a:e}; add {c:e}, {t2:e}; rol {c:e}, 15; add {b:e}, {t1:e}; add {c:e}, {d:e}; add {b:e}, -0x14792c6f",
            "mov {t2:e}, {a:e}; not {t2:e}; or {t2:e}, {c:e}; xor {t2:e}, {d:e}; add {b:e}, {t2:e}; rol {b:e}, 21; add {b:e}, {c:e}",
            p = in(reg) ptr, a = inout(reg) a, b = inout(reg) b, c = inout(reg) c, d = inout(reg) d,
            t1 = out(reg) _, t2 = out(reg) _, options(nostack, readonly),
        );
    }
    st[0] = st[0].wrapping_add(a); st[1] = st[1].wrapping_add(b);
    st[2] = st[2].wrapping_add(c); st[3] = st[3].wrapping_add(d);
}

#[cfg(not(target_arch = "x86_64"))]
fn compress_block(st: &mut [u32; 4], blk: &[u8; 64]) {
    let mut x = [0u32; 16];
    for (i, w) in x.iter_mut().enumerate() {
        let o = i * 4;
        *w = u32::from_le_bytes([blk[o], blk[o + 1], blk[o + 2], blk[o + 3]]);
    }
    let (mut a, mut b, mut c, mut d) = (st[0], st[1], st[2], st[3]);
    let s: [u32; 64] = [
        7,12,17,22,7,12,17,22,7,12,17,22,7,12,17,22, 5,9,14,20,5,9,14,20,5,9,14,20,5,9,14,20,
        4,11,16,23,4,11,16,23,4,11,16,23,4,11,16,23, 6,10,15,21,6,10,15,21,6,10,15,21,6,10,15,21,
    ];
    for i in 0..64 {
        let (f, g) = match i {
            0..=15 => (((c ^ d) & b) ^ d, i),
            16..=31 => (((b ^ c) & d) ^ c, (5 * i + 1) % 16),
            32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        let next = d;
        d = c;
        c = b;
        b = b.wrapping_add(a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(x[g]).rotate_left(s[i]));
        a = next;
    }
    st[0] = st[0].wrapping_add(a); st[1] = st[1].wrapping_add(b);
    st[2] = st[2].wrapping_add(c); st[3] = st[3].wrapping_add(d);
}

#[derive(Clone)]
pub(crate) struct FastMd5 {
    state: [u32; 4],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

pub(crate) fn new_fast_md5() -> FastMd5 {
    FastMd5 { state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476], buf: [0u8; 64], buf_len: 0, total_len: 0 }
}

pub(crate) fn update_fast_md5(h: &mut FastMd5, mut data: &[u8]) {
    h.total_len = h.total_len.wrapping_add(data.len() as u64);
    if h.buf_len > 0 {
        let take = (64 - h.buf_len).min(data.len());
        h.buf[h.buf_len..h.buf_len + take].copy_from_slice(&data[..take]);
        h.buf_len += take;
        data = &data[take..];
        if h.buf_len == 64 {
            let blk = h.buf;
            compress_block(&mut h.state, &blk);
            h.buf_len = 0;
        }
    }
    let (blocks, rem) = data.as_chunks::<64>();
    for blk in blocks {
        compress_block(&mut h.state, blk);
    }
    if !rem.is_empty() {
        h.buf[..rem.len()].copy_from_slice(rem);
        h.buf_len = rem.len();
    }
}

pub(crate) fn finalize_fast_md5(mut h: FastMd5) -> [u8; 16] {
    let bit_len = h.total_len.wrapping_mul(8);
    h.buf[h.buf_len] = 0x80;
    h.buf_len += 1;
    if h.buf_len > 56 {
        h.buf[h.buf_len..64].fill(0);
        let blk = h.buf;
        compress_block(&mut h.state, &blk);
        h.buf.fill(0);
    } else {
        h.buf[h.buf_len..56].fill(0);
    }
    h.buf[56..64].copy_from_slice(&bit_len.to_le_bytes());
    let blk = h.buf;
    compress_block(&mut h.state, &blk);
    let mut out = [0u8; 16];
    for (i, w) in h.state.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use md5::{Digest, Md5};

    #[test]
    fn fast_md5_matches_rfc1321_and_md5_crate_across_chunk_boundaries() {
        let cases: Vec<Vec<u8>> = vec![
            b"".to_vec(), b"a".to_vec(), b"abc".to_vec(), b"message digest".to_vec(),
            b"abcdefghijklmnopqrstuvwxyz".to_vec(),
            vec![0x5Au8; 55], vec![0x5Au8; 56], vec![0x5Au8; 63], vec![0x5Au8; 64], vec![0x5Au8; 65],
            (0..300_007usize).map(|i| ((i * 31 + 17) & 0xFF) as u8).collect(),
        ];
        for c in &cases {
            let expected: [u8; 16] = Md5::digest(c).into();
            let mut f = new_fast_md5();
            for part in c.chunks(13_107) { update_fast_md5(&mut f, part); }
            assert_eq!(finalize_fast_md5(f), expected, "mismatch len={}", c.len());
        }
    }
}
