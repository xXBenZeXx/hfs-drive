//! Which characters a name may have. APFS brings every name into a form that does not depend on upper
//! and lower case and on how accents are stored. This is only possible for characters that exist, so
//! macOS refuses names with others, and also with those that are newer than itself. A drive must never
//! get such names from Windows either.

use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

/// The versions of Unicode that macOS has learned one after the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Characters {
    Unicode9,
    Unicode13,
    Unicode14,
    Unicode15,
    Unicode16,
    Unicode17,
}

/// Longest row of accents on one letter. This is what Unicode recommends, macOS accepts one more.
const MOST_ACCENTS: usize = 30;

impl Characters {
    /// Those of the newest Mac that has ever opened a container. It leaves the version of its APFS there,
    /// "2811.160.7.0.4" as 2811160007000004. If there is none, only old Macs have used the container.
    pub fn of(version: u64) -> Characters {
        match version / 1_000_000_000_000 {
            // macOS 26.4
            2811.. => Characters::Unicode17,
            // macOS 26.0
            2632.. => Characters::Unicode16,
            // macOS 14 and 15
            2235.. => Characters::Unicode15,
            // macOS 13
            2142.. => Characters::Unicode14,
            // macOS 11 and 12
            1677.. => Characters::Unicode13,
            _ => Characters::Unicode9,
        }
    }

    /// Whether this Mac accepts a name.
    pub fn allow(self, name: &str) -> bool {
        if name.is_ascii() {
            return true;
        }
        let mut accents = 0;
        name.chars().all(|c| added(c).is_some_and(|version| version <= self))
            && name.nfd().all(|c| {
                accents = if canonical_combining_class(c) == 0 { 0 } else { accents + 1 };
                accents <= MOST_ACCENTS
            })
    }
}

/// The first of the versions that has a character.
fn added(c: char) -> Option<Characters> {
    static TABLE: OnceLock<Vec<(u32, u32, Characters)>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let number = |s| u32::from_str_radix(s, 16).expect("a number");
        let mut all = Vec::new();
        for (version, ranges) in ADDED {
            for r in ranges.split(' ') {
                let (first, last) = r.split_once('-').unwrap_or((r, r));
                all.push((number(first), number(last), version));
            }
        }
        all.sort_unstable();
        all
    });
    let next = table.partition_point(|r| r.0 <= u32::from(c));
    table[..next].last().filter(|r| u32::from(c) <= r.1).map(|r| r.2)
}

/// The characters of Unicode 9, and then those that were new in the later versions, as ranges of their
/// numbers. Made from the Unicode Character Database, its licence is in THIRD-PARTY.txt.
static ADDED: [(Characters, &str); 6] = [
    (
        Characters::Unicode9,
        "0-377 37a-37f 384-38a 38c 38e-3a1 3a3-52f 531-556 559-55f 561-587 589-58a 58d-58f 591-5c7 5d0-5ea \
         5f0-5f4 600-61c 61e-70d 70f-74a 74d-7b1 7c0-7fa 800-82d 830-83e 840-85b 85e 8a0-8b4 8b6-8bd 8d4-983 \
         985-98c 98f-990 993-9a8 9aa-9b0 9b2 9b6-9b9 9bc-9c4 9c7-9c8 9cb-9ce 9d7 9dc-9dd 9df-9e3 9e6-9fb a01-a03 \
         a05-a0a a0f-a10 a13-a28 a2a-a30 a32-a33 a35-a36 a38-a39 a3c a3e-a42 a47-a48 a4b-a4d a51 a59-a5c a5e \
         a66-a75 a81-a83 a85-a8d a8f-a91 a93-aa8 aaa-ab0 ab2-ab3 ab5-ab9 abc-ac5 ac7-ac9 acb-acd ad0 ae0-ae3 \
         ae6-af1 af9 b01-b03 b05-b0c b0f-b10 b13-b28 b2a-b30 b32-b33 b35-b39 b3c-b44 b47-b48 b4b-b4d b56-b57 \
         b5c-b5d b5f-b63 b66-b77 b82-b83 b85-b8a b8e-b90 b92-b95 b99-b9a b9c b9e-b9f ba3-ba4 ba8-baa bae-bb9 \
         bbe-bc2 bc6-bc8 bca-bcd bd0 bd7 be6-bfa c00-c03 c05-c0c c0e-c10 c12-c28 c2a-c39 c3d-c44 c46-c48 c4a-c4d \
         c55-c56 c58-c5a c60-c63 c66-c6f c78-c83 c85-c8c c8e-c90 c92-ca8 caa-cb3 cb5-cb9 cbc-cc4 cc6-cc8 cca-ccd \
         cd5-cd6 cde ce0-ce3 ce6-cef cf1-cf2 d01-d03 d05-d0c d0e-d10 d12-d3a d3d-d44 d46-d48 d4a-d4f d54-d63 \
         d66-d7f d82-d83 d85-d96 d9a-db1 db3-dbb dbd dc0-dc6 dca dcf-dd4 dd6 dd8-ddf de6-def df2-df4 e01-e3a \
         e3f-e5b e81-e82 e84 e87-e88 e8a e8d e94-e97 e99-e9f ea1-ea3 ea5 ea7 eaa-eab ead-eb9 ebb-ebd ec0-ec4 ec6 \
         ec8-ecd ed0-ed9 edc-edf f00-f47 f49-f6c f71-f97 f99-fbc fbe-fcc fce-fda 1000-10c5 10c7 10cd 10d0-1248 \
         124a-124d 1250-1256 1258 125a-125d 1260-1288 128a-128d 1290-12b0 12b2-12b5 12b8-12be 12c0 12c2-12c5 \
         12c8-12d6 12d8-1310 1312-1315 1318-135a 135d-137c 1380-1399 13a0-13f5 13f8-13fd 1400-169c 16a0-16f8 \
         1700-170c 170e-1714 1720-1736 1740-1753 1760-176c 176e-1770 1772-1773 1780-17dd 17e0-17e9 17f0-17f9 \
         1800-180e 1810-1819 1820-1877 1880-18aa 18b0-18f5 1900-191e 1920-192b 1930-193b 1940 1944-196d 1970-1974 \
         1980-19ab 19b0-19c9 19d0-19da 19de-1a1b 1a1e-1a5e 1a60-1a7c 1a7f-1a89 1a90-1a99 1aa0-1aad 1ab0-1abe \
         1b00-1b4b 1b50-1b7c 1b80-1bf3 1bfc-1c37 1c3b-1c49 1c4d-1c88 1cc0-1cc7 1cd0-1cf6 1cf8-1cf9 1d00-1df5 \
         1dfb-1f15 1f18-1f1d 1f20-1f45 1f48-1f4d 1f50-1f57 1f59 1f5b 1f5d 1f5f-1f7d 1f80-1fb4 1fb6-1fc4 1fc6-1fd3 \
         1fd6-1fdb 1fdd-1fef 1ff2-1ff4 1ff6-1ffe 2000-2064 2066-2071 2074-208e 2090-209c 20a0-20be 20d0-20f0 \
         2100-218b 2190-23fe 2400-2426 2440-244a 2460-2b73 2b76-2b95 2b98-2bb9 2bbd-2bc8 2bca-2bd1 2bec-2bef \
         2c00-2c2e 2c30-2c5e 2c60-2cf3 2cf9-2d25 2d27 2d2d 2d30-2d67 2d6f-2d70 2d7f-2d96 2da0-2da6 2da8-2dae \
         2db0-2db6 2db8-2dbe 2dc0-2dc6 2dc8-2dce 2dd0-2dd6 2dd8-2dde 2de0-2e44 2e80-2e99 2e9b-2ef3 2f00-2fd5 \
         2ff0-2ffb 3000-303f 3041-3096 3099-30ff 3105-312d 3131-318e 3190-31ba 31c0-31e3 31f0-321e 3220-32fe \
         3300-4db5 4dc0-9fd5 a000-a48c a490-a4c6 a4d0-a62b a640-a6f7 a700-a7ae a7b0-a7b7 a7f7-a82b a830-a839 \
         a840-a877 a880-a8c5 a8ce-a8d9 a8e0-a8fd a900-a953 a95f-a97c a980-a9cd a9cf-a9d9 a9de-a9fe aa00-aa36 \
         aa40-aa4d aa50-aa59 aa5c-aac2 aadb-aaf6 ab01-ab06 ab09-ab0e ab11-ab16 ab20-ab26 ab28-ab2e ab30-ab65 \
         ab70-abed abf0-abf9 ac00-d7a3 d7b0-d7c6 d7cb-d7fb e000-fa6d fa70-fad9 fb00-fb06 fb13-fb17 fb1d-fb36 \
         fb38-fb3c fb3e fb40-fb41 fb43-fb44 fb46-fbc1 fbd3-fd3f fd50-fd8f fd92-fdc7 fdf0-fdfd fe00-fe19 fe20-fe52 \
         fe54-fe66 fe68-fe6b fe70-fe74 fe76-fefc feff ff01-ffbe ffc2-ffc7 ffca-ffcf ffd2-ffd7 ffda-ffdc ffe0-ffe6 \
         ffe8-ffee fff9-fffd 10000-1000b 1000d-10026 10028-1003a 1003c-1003d 1003f-1004d 10050-1005d 10080-100fa \
         10100-10102 10107-10133 10137-1018e 10190-1019b 101a0 101d0-101fd 10280-1029c 102a0-102d0 102e0-102fb \
         10300-10323 10330-1034a 10350-1037a 10380-1039d 1039f-103c3 103c8-103d5 10400-1049d 104a0-104a9 \
         104b0-104d3 104d8-104fb 10500-10527 10530-10563 1056f 10600-10736 10740-10755 10760-10767 10800-10805 \
         10808 1080a-10835 10837-10838 1083c 1083f-10855 10857-1089e 108a7-108af 108e0-108f2 108f4-108f5 \
         108fb-1091b 1091f-10939 1093f 10980-109b7 109bc-109cf 109d2-10a03 10a05-10a06 10a0c-10a13 10a15-10a17 \
         10a19-10a33 10a38-10a3a 10a3f-10a47 10a50-10a58 10a60-10a9f 10ac0-10ae6 10aeb-10af6 10b00-10b35 \
         10b39-10b55 10b58-10b72 10b78-10b91 10b99-10b9c 10ba9-10baf 10c00-10c48 10c80-10cb2 10cc0-10cf2 \
         10cfa-10cff 10e60-10e7e 11000-1104d 11052-1106f 1107f-110c1 110d0-110e8 110f0-110f9 11100-11134 \
         11136-11143 11150-11176 11180-111cd 111d0-111df 111e1-111f4 11200-11211 11213-1123e 11280-11286 11288 \
         1128a-1128d 1128f-1129d 1129f-112a9 112b0-112ea 112f0-112f9 11300-11303 11305-1130c 1130f-11310 \
         11313-11328 1132a-11330 11332-11333 11335-11339 1133c-11344 11347-11348 1134b-1134d 11350 11357 \
         1135d-11363 11366-1136c 11370-11374 11400-11459 1145b 1145d 11480-114c7 114d0-114d9 11580-115b5 \
         115b8-115dd 11600-11644 11650-11659 11660-1166c 11680-116b7 116c0-116c9 11700-11719 1171d-1172b \
         11730-1173f 118a0-118f2 118ff 11ac0-11af8 11c00-11c08 11c0a-11c36 11c38-11c45 11c50-11c6c 11c70-11c8f \
         11c92-11ca7 11ca9-11cb6 12000-12399 12400-1246e 12470-12474 12480-12543 13000-1342e 14400-14646 \
         16800-16a38 16a40-16a5e 16a60-16a69 16a6e-16a6f 16ad0-16aed 16af0-16af5 16b00-16b45 16b50-16b59 \
         16b5b-16b61 16b63-16b77 16b7d-16b8f 16f00-16f44 16f50-16f7e 16f8f-16f9f 16fe0 17000-187ec 18800-18af2 \
         1b000-1b001 1bc00-1bc6a 1bc70-1bc7c 1bc80-1bc88 1bc90-1bc99 1bc9c-1bca3 1d000-1d0f5 1d100-1d126 \
         1d129-1d1e8 1d200-1d245 1d300-1d356 1d360-1d371 1d400-1d454 1d456-1d49c 1d49e-1d49f 1d4a2 1d4a5-1d4a6 \
         1d4a9-1d4ac 1d4ae-1d4b9 1d4bb 1d4bd-1d4c3 1d4c5-1d505 1d507-1d50a 1d50d-1d514 1d516-1d51c 1d51e-1d539 \
         1d53b-1d53e 1d540-1d544 1d546 1d54a-1d550 1d552-1d6a5 1d6a8-1d7cb 1d7ce-1da8b 1da9b-1da9f 1daa1-1daaf \
         1e000-1e006 1e008-1e018 1e01b-1e021 1e023-1e024 1e026-1e02a 1e800-1e8c4 1e8c7-1e8d6 1e900-1e94a \
         1e950-1e959 1e95e-1e95f 1ee00-1ee03 1ee05-1ee1f 1ee21-1ee22 1ee24 1ee27 1ee29-1ee32 1ee34-1ee37 1ee39 \
         1ee3b 1ee42 1ee47 1ee49 1ee4b 1ee4d-1ee4f 1ee51-1ee52 1ee54 1ee57 1ee59 1ee5b 1ee5d 1ee5f 1ee61-1ee62 \
         1ee64 1ee67-1ee6a 1ee6c-1ee72 1ee74-1ee77 1ee79-1ee7c 1ee7e 1ee80-1ee89 1ee8b-1ee9b 1eea1-1eea3 \
         1eea5-1eea9 1eeab-1eebb 1eef0-1eef1 1f000-1f02b 1f030-1f093 1f0a0-1f0ae 1f0b1-1f0bf 1f0c1-1f0cf \
         1f0d1-1f0f5 1f100-1f10c 1f110-1f12e 1f130-1f16b 1f170-1f1ac 1f1e6-1f202 1f210-1f23b 1f240-1f248 \
         1f250-1f251 1f300-1f6d2 1f6e0-1f6ec 1f6f0-1f6f6 1f700-1f773 1f780-1f7d4 1f800-1f80b 1f810-1f847 \
         1f850-1f859 1f860-1f887 1f890-1f8ad 1f910-1f91e 1f920-1f927 1f930 1f933-1f93e 1f940-1f94b 1f950-1f95e \
         1f980-1f991 1f9c0 20000-2a6d6 2a700-2b734 2b740-2b81d 2b820-2cea1 2f800-2fa1d e0001 e0020-e007f \
         e0100-e01ef f0000-ffffd 100000-10fffd",
    ),
    (
        Characters::Unicode13,
        "560 588 5ef 7fd-7ff 860-86a 8be-8c7 8d3 9fc-9fe a76 afa-aff b55 c04 c77 c84 d00 d04 d3b-d3c d81 e86 e89 \
         e8c e8e-e93 e98 ea0 ea8-ea9 eac eba 1878 1abf-1ac0 1c90-1cba 1cbd-1cbf 1cf7 1cfa 1df6-1df9 20bf 23ff \
         2b97 2bba-2bbc 2bc9 2bd2-2beb 2bf0-2bff 2e45-2e52 312e-312f 31bb-31bf 32ff 4db6-4dbf 9fd6-9ffc a7af \
         a7b8-a7bf a7c2-a7ca a7f5-a7f6 a82c a8fe-a8ff ab66-ab6b 1019c 1032d-1032f 10a34-10a35 10a48 10d00-10d27 \
         10d30-10d39 10e80-10ea9 10eab-10ead 10eb0-10eb1 10f00-10f27 10f30-10f59 10fb0-10fcb 10fe0-10ff6 110cd \
         11144-11147 111ce-111cf 1133b 1145a 1145e-11461 116b8 1171a 11800-1183b 11900-11906 11909 1190c-11913 \
         11915-11916 11918-11935 11937-11938 1193b-11946 11950-11959 119a0-119a7 119aa-119d7 119da-119e4 \
         11a00-11a47 11a50-11aa2 11d00-11d06 11d08-11d09 11d0b-11d36 11d3a 11d3c-11d3d 11d3f-11d47 11d50-11d59 \
         11d60-11d65 11d67-11d68 11d6a-11d8e 11d90-11d91 11d93-11d98 11da0-11da9 11ee0-11ef8 11fb0 11fc0-11ff1 \
         11fff 13430-13438 16e40-16e9a 16f45-16f4a 16f4f 16f7f-16f87 16fe1-16fe4 16ff0-16ff1 187ed-187f7 \
         18af3-18cd5 18d00-18d08 1b002-1b11e 1b150-1b152 1b164-1b167 1b170-1b2fb 1d2e0-1d2f3 1d372-1d378 \
         1e100-1e12c 1e130-1e13d 1e140-1e149 1e14e-1e14f 1e2c0-1e2f9 1e2ff 1e94b 1ec71-1ecb4 1ed01-1ed3d \
         1f10d-1f10f 1f12f 1f16c-1f16f 1f1ad 1f260-1f265 1f6d3-1f6d7 1f6f7-1f6fc 1f7d5-1f7d8 1f7e0-1f7eb \
         1f8b0-1f8b1 1f900-1f90f 1f91f 1f928-1f92f 1f931-1f932 1f93f 1f94c-1f94f 1f95f-1f978 1f97a-1f97f \
         1f992-1f9bf 1f9c1-1f9cb 1f9cd-1fa53 1fa60-1fa6d 1fa70-1fa74 1fa78-1fa7a 1fa80-1fa86 1fa90-1faa8 \
         1fab0-1fab6 1fac0-1fac2 1fad0-1fad6 1fb00-1fb92 1fb94-1fbca 1fbf0-1fbf9 2a6d7-2a6dd 2ceb0-2ebe0 \
         30000-3134a",
    ),
    (
        Characters::Unicode14,
        "61d 870-88e 890-891 898-89f 8b5 8c8-8d2 c3c c5d cdd 170d 1715 171f 180f 1ac1-1ace 1b4c 1b7d-1b7e 1dfa \
         20c0 2c2f 2c5f 2e53-2e5d 9ffd-9fff a7c0-a7c1 a7d0-a7d1 a7d3 a7d5-a7d9 a7f2-a7f4 fbc2 fd40-fd4f fdcf \
         fdfe-fdff 10570-1057a 1057c-1058a 1058c-10592 10594-10595 10597-105a1 105a3-105b1 105b3-105b9 \
         105bb-105bc 10780-10785 10787-107b0 107b2-107ba 10f70-10f89 11070-11075 110c2 116b9 11740-11746 \
         11ab0-11abf 12f90-12ff2 16a70-16abe 16ac0-16ac9 1aff0-1aff3 1aff5-1affb 1affd-1affe 1b11f-1b122 \
         1cf00-1cf2d 1cf30-1cf46 1cf50-1cfc3 1d1e9-1d1ea 1df00-1df1e 1e290-1e2ae 1e7e0-1e7e6 1e7e8-1e7eb \
         1e7ed-1e7ee 1e7f0-1e7fe 1f6dd-1f6df 1f7f0 1f979 1f9cc 1fa7b-1fa7c 1faa9-1faac 1fab7-1faba 1fac3-1fac5 \
         1fad7-1fad9 1fae0-1fae7 1faf0-1faf6 2a6de-2a6df 2b735-2b738",
    ),
    (
        Characters::Unicode15,
        "cf3 ece 10efd-10eff 1123f-11241 11b00-11b09 11f00-11f10 11f12-11f3a 11f3e-11f59 1342f 13439-13455 1b132 \
         1b155 1d2c0-1d2d3 1df25-1df2a 1e030-1e06d 1e08f 1e4d0-1e4f9 1f6dc 1f774-1f776 1f77b-1f77f 1f7d9 \
         1fa75-1fa77 1fa87-1fa88 1faad-1faaf 1fabb-1fabd 1fabf 1face-1facf 1fada-1fadb 1fae8 1faf7-1faf8 2b739 \
         31350-323af",
    ),
    (
        Characters::Unicode16,
        "897 1b4e-1b4f 1b7f 1c89-1c8a 2427-2429 2ffc-2fff 31e4-31e5 31ef a7cb-a7cd a7da-a7dc 105c0-105f3 \
         10d40-10d65 10d69-10d85 10d8e-10d8f 10ec2-10ec4 10efc 11380-11389 1138b 1138e 11390-113b5 113b7-113c0 \
         113c2 113c5 113c7-113ca 113cc-113d5 113d7-113d8 113e1-113e2 116d0-116e3 11bc0-11be1 11bf0-11bf9 11f5a \
         13460-143fa 16100-16139 16d40-16d79 18cff 1cc00-1ccf9 1cd00-1ceb3 1e5d0-1e5fa 1e5ff 1f8b2-1f8bb \
         1f8c0-1f8c1 1fa89 1fa8f 1fabe 1fac6 1fadc 1fadf 1fae9 1fbcb-1fbef 2ebf0-2ee5d",
    ),
    (
        Characters::Unicode17,
        "88f c5c cdc 1acf-1add 1ae0-1aeb 20c1 2b96 a7ce-a7cf a7d2 a7d4 a7f1 fbc3-fbd2 fd90-fd91 fdc8-fdce \
         10940-10959 10ec5-10ec7 10ed0-10ed8 10efa-10efb 11b60-11b67 11db0-11ddb 11de0-11de9 16ea0-16eb8 \
         16ebb-16ed3 16ff2-16ff6 187f8-187ff 18d09-18d1e 18d80-18df2 1ccfa-1ccfc 1ceba-1ced0 1cee0-1cef0 \
         1e6c0-1e6de 1e6e0-1e6f5 1e6fe-1e6ff 1f6d8 1f777-1f77a 1f8d0-1f8d8 1fa54-1fa57 1fa8a 1fa8e 1fac8 1facd \
         1faea 1faef 1fbfa 2b73a-2b73f 2cea2-2cead 323b0-33479",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Characters; 6] = [
        Characters::Unicode9,
        Characters::Unicode13,
        Characters::Unicode14,
        Characters::Unicode15,
        Characters::Unicode16,
        Characters::Unicode17,
    ];

    #[test]
    fn as_many_characters_as_unicode_says() {
        let published = [128_172, 143_859, 144_697, 149_186, 154_998, 159_801];
        let mut found = [0; 6];
        for version in ('\0'..=char::MAX).filter_map(added) {
            ALL.iter().zip(&mut found).filter(|(v, _)| version <= **v).for_each(|(_, n)| *n += 1);
        }
        // Control characters and those for private use are not part of these numbers.
        assert_eq!(found, published.map(|n| n + 65 + 137_468));
    }

    #[test]
    fn newer_macs_know_more_characters() {
        let known = |c: &str| ALL.iter().position(|v| v.allow(&format!("a {c}.txt")));
        // One of the emojis of each version.
        let emojis = ["🎄", "🥰", "🫶", "🩷", "\u{1FAE9}", "\u{1FAEA}"];
        assert_eq!(emojis.map(known), [0, 1, 2, 3, 4, 5].map(Some));
        assert_eq!(["", "ä", "日本語", "\u{F8FF}", "🏴\u{E0067}\u{E007F}"].map(known), [Some(0); 5]);
        // Numbers without a character, also those that will never have one.
        assert_eq!(["\u{378}", "\u{FDD0}", "\u{FFFF}", "\u{33480}", "\u{E0002}", "\u{10FFFF}"].map(known), [None; 6]);
    }

    #[test]
    fn the_version_says_what_a_mac_knows() {
        let of = |major: u64, minor: u64| Characters::of(major * 1_000_000_000_000 + minor * 1_000_000_000);
        assert_eq!(Characters::of(2811160007000004), Characters::Unicode17);
        assert_eq!(Characters::of(0), Characters::Unicode9);
        for (major, characters) in [
            (1412, Characters::Unicode9),
            (1677, Characters::Unicode13),
            (1934, Characters::Unicode13),
            (2142, Characters::Unicode14),
            (2236, Characters::Unicode15),
            (2332, Characters::Unicode15),
            (2632, Characters::Unicode16),
            (3288, Characters::Unicode17),
        ] {
            assert_eq!(of(major, 0), characters, "{major}");
            assert_eq!(of(major, 999), characters, "{major}");
        }
    }

    #[test]
    fn accents_have_a_limit() {
        let mac = Characters::Unicode17;
        let accents = |n| "\u{301}".repeat(n);
        assert!(mac.allow(&format!("a{}", accents(30))) && !mac.allow(&format!("a{}", accents(31))));
        // "ấ" already has two of them.
        assert!(mac.allow(&format!("ấ{}", accents(28))) && !mac.allow(&format!("ấ{}", accents(29))));
        assert!(mac.allow(&format!("a{0}b{0}c", accents(30))));
    }
}
