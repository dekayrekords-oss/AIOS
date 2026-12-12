//! AMD GPU IP-discovery table parser (GPU-7 step 3).
//!
//! Every AMD GPU since Navi1x ships an "IP discovery" binary the PSP hands to
//! the driver: a header with a signature, a byte-sum checksum, per-table
//! offsets/checksums, a die/IP walk that yields the version of every hardware
//! block (GC, SDMA, MP1, HDP, ...), and a harvest table listing disabled
//! instances. AIOS reads the same table to pick the register set and the
//! firmware family instead of hardcoding a part number — this is the plan's
//! `docs/plans/GPU7_AMD_RAPHAEL.md` §4 step 3, and the exit test's "require GC
//! 10.3.6/10.3.7" check rides on [`Discovery::gc_version`].
//!
//! Reference: Linux `drivers/gpu/drm/amd/amdgpu/amdgpu_discovery.c` (the file
//! this module mirrors, function for function, with line citations below) and
//! `drivers/gpu/drm/amd/include/discovery.h` (the on-wire structures). This is
//! a reimplementation from the MIT/X11 headers and driver sources — no driver
//! code text is copied, and no firmware blob was ever read (the blobs' licence
//! forbids disassembly, `docs/research/GPU_LICENCES.md` §7.2).
//!
//! Pure `no_std`: no `crate::` dependencies and no allocator, so
//! `xtask/src/gpu_tests.rs` compiles this exact file and runs it against
//! synthetic blobs. The kernel does not wire it in yet (no `mod` declaration
//! anywhere); that is a later step.

/// `binary_header::binary_signature` (`discovery.h:28`).
pub const BINARY_SIGNATURE: u32 = 0x28211407;
/// `ip_discovery_header::signature` (`discovery.h:29`).
pub const DISCOVERY_TABLE_SIGNATURE: u32 = 0x53445049;
/// `gpu_info_header::table_id` of the GC/gpu-info table (`discovery.h:30`).
pub const GC_TABLE_ID: u32 = 0x4347;
/// `harvest_info_header::signature` (`discovery.h:31`).
pub const HARVEST_TABLE_SIGNATURE: u32 = 0x56524148;
/// `vcn_info_header::table_id` (`discovery.h:32`); validated, not parsed.
pub const VCN_INFO_TABLE_ID: u32 = 0x004E4356;

/// Table ids, `discovery.h:36-44` (`enum table`).
pub const TABLE_IP_DISCOVERY: usize = 0;
/// `discovery.h:37`.
pub const TABLE_GC: usize = 1;
/// `discovery.h:38`.
pub const TABLE_HARVEST_INFO: usize = 2;
/// `discovery.h:39`.
pub const TABLE_VCN_INFO: usize = 3;
/// `discovery.h:40`.
pub const TABLE_MALL_INFO: usize = 4;
/// `discovery.h:41`.
pub const TABLE_NPS_INFO: usize = 5;
/// `discovery.h:42`.
pub const TABLE_MEM_RESERVED_INFO: usize = 6;
/// `TOTAL_TABLES`, `discovery.h:43`: table entries in a v1 header.
pub const TOTAL_TABLES: usize = 7;

/// `GC_HWID` (`soc15_hw_ip.h:32`), the GC block we care about for GPU-7.
pub const GC_HWID: u16 = 11;
/// `SDMA0_HWID` (`soc15_hw_ip.h:59`).
pub const SDMA0_HWID: u16 = 42;
/// `HDP_HWID` (`soc15_hw_ip.h:58`).
pub const HDP_HWID: u16 = 41;
/// `MP1_HWID` (`soc15_hw_ip.h:25`), the PSP/MP1 block.
pub const MP1_HWID: u16 = 1;

/// Bytes before the first `table_info` in a v1/v0 header:
/// `binary_signature`(4) + `version_major`(2) + `version_minor`(2) +
/// `binary_checksum`(2) + `binary_size`(2) = 12 (`discovery.h:62-70`).
pub const V1_TABLES_OFFSET: usize = 12;
/// Bytes before the first `table_info` in a v2 header: the v1 layout plus
/// `num_tables`(2) and `padding`(2) = 16 (`discovery.h:73-84`).
pub const V2_TABLES_OFFSET: usize = 16;
/// Offset where the whole-binary checksum starts:
/// `offsetof(binary_header, binary_checksum) + sizeof(binary_checksum)` = 8+2.
/// Linux computes exactly this in `amdgpu_discovery_init`
/// (`amdgpu_discovery.c:785-786`).
pub const BINARY_CHECKSUM_OFFSET: usize = 10;
/// Minimum blob length Linux accepts before touching any header field:
/// `offsetof(struct binary_header, binary_size) + sizeof(binary_size)` = 8+2+2
/// (`amdgpu_discovery.c:466-468`).
pub const MIN_BINARY_LEN: usize = 12;
/// `sizeof(struct harvest_table)` = 8 (header) + 32 * 4 (list) = 136;
/// Linux uses this fixed size for the harvest table's checksum range
/// (`discovery.h:463-476`, `amdgpu_discovery.c:680-686`).
pub const HARVEST_TABLE_BYTES: usize = 136;
/// Entries in `harvest_table::list[]` (`discovery.h:475`).
pub const HARVEST_TABLE_ENTRIES: usize = 32;

/// Ceiling on the IP walk. Bounded arrays only (no allocator in this crate):
/// a real card lists tens of blocks, dies are single-digit on this family.
pub const MAX_IPS: usize = 64;
/// Ceiling on parsed harvest entries; the walk stops at the `hw_id == 0`
/// terminator long before this (`amdgpu_discovery.c:944-948`).
pub const MAX_HARVEST: usize = HARVEST_TABLE_ENTRIES;
/// Base addresses kept per IP; `num_base_address` is a `u8`, but 4 covers
/// every block GPU-7 touches (GC, SDMA, MP1, HDP).
pub const MAX_BASE_ADDRESSES: usize = 4;

/// Why a blob was refused. All variants are reporting: the caller prints them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveryError {
    /// Blob shorter than [`MIN_BINARY_LEN`] (`amdgpu_discovery.c:466-468`).
    TooSmall,
    /// `binary_signature` mismatch (`amdgpu_discovery.c:509-515, 735-746`).
    BadSignature {
        /// The value read from the blob.
        got: u32,
    },
    /// `version_major` not 0/1/2 (`amdgpu_discovery.c:604-614`).
    BadVersion {
        /// `binary_header::version_major`.
        major: u16,
    },
    /// Whole-binary byte sum mismatch (`amdgpu_discovery.c:788-797`).
    BadBinaryChecksum {
        /// `binary_header::binary_checksum`.
        expected: u16,
        /// Byte sum we computed over `[BINARY_CHECKSUM_OFFSET, binary_size)`.
        computed: u16,
    },
    /// `binary_size` exceeds the blob we were handed.
    BinarySizeOverrun {
        /// `binary_header::binary_size`.
        binary_size: u16,
        /// Blob length.
        blob_len: usize,
    },
    /// A present table's signature does not match its id
    /// (`amdgpu_discovery.c:705-710`).
    BadTableSignature {
        /// [`TABLE_IP_DISCOVERY`], [`TABLE_GC`], [`TABLE_HARVEST_INFO`] or [`TABLE_VCN_INFO`].
        table: usize,
        /// Value found at the table.
        got: u32,
        /// Value the id requires.
        expected: u32,
    },
    /// A present table's byte sum does not match its `table_info`
    /// (`amdgpu_discovery.c:712-717`).
    BadTableChecksum {
        /// Table id, as above.
        table: usize,
        /// `table_info::checksum`.
        expected: u16,
        /// Byte sum over the table.
        computed: u16,
    },
    /// Table data runs past the end of the blob.
    TableTruncated {
        /// Table id, as above.
        table: usize,
        /// Byte offset of the table's first byte.
        offset: usize,
    },
    /// `die_header::die_id` does not equal the die's index
    /// (`amdgpu_discovery.c:1891-1895`).
    BadDieId {
        /// Index in `ip_discovery_header::die_info[]`.
        expected: u16,
        /// `die_header::die_id`.
        got: u16,
    },
    /// The IP walk ran past the blob (`amdgpu_discovery.c:1970-1975` does not
    /// bounds-check; a sovereign kernel driver must).
    TruncatedIps {
        /// Byte offset the walk reached.
        at: usize,
    },
    /// More IPs than [`MAX_IPS`].
    TooManyIps {
        /// IP index that overflowed.
        count: usize,
    },
}

/// One `table_info` entry: `{u16 offset, u16 checksum, u16 size, u16 padding}`,
/// 8 bytes (`discovery.h:54-60`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableInfo {
    /// Byte offset of the table inside the binary.
    pub offset: u16,
    /// Byte sum of the table's bytes.
    pub checksum: u16,
    /// Table size in bytes (0 when the table is absent).
    pub size: u16,
}

/// One hardware block as listed in the IP-discovery table. Layout per entry:
/// `hw_id`(u16) `number_instance`(u8) `num_base_address`(u8) `major`(u8)
/// `minor`(u8) `revision`(u8) flags(u8, low nibble `harvest` for table
/// version <= 2, `sub_revision`|`variant` for >= 3) then the base addresses
/// (`discovery.h:104-131` for the classic layout, `:147-161` for ip_v4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpEntry {
    /// Hardware id (e.g. [`GC_HWID`]).
    pub hw_id: u16,
    /// Instance number of this block.
    pub instance: u8,
    /// How many base addresses follow the header fields.
    pub num_base_address: u8,
    /// HCID major.
    pub major: u8,
    /// HCID minor.
    pub minor: u8,
    /// HCID revision.
    pub revision: u8,
    /// HCID sub-revision; 0 for table version < 3 (`amdgpu_discovery.c:2035-2041`).
    pub sub_revision: u8,
    /// HW variant; 0 for table version < 3.
    pub variant: u8,
    /// Harvest bit from the entry itself: the block is disabled
    /// (`discovery.h:120`).
    pub harvest: bool,
    /// Block register base in dwords (`amdgpu_discovery.c:1957-1967` stores
    /// the dword-addressed base; the 64-bit path keeps only the low 32 bits).
    pub base_address: [u32; MAX_BASE_ADDRESSES],
}

/// One `harvest_info` entry: `{u16 hw_id, u8 number_instance, u8 reserved}`
/// (`discovery.h:468-475`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarvestEntry {
    /// Hardware id of the harvested (disabled) block.
    pub hw_id: u16,
    /// Instance that is disabled.
    pub instance: u8,
}

/// A validated discovery binary, ready to answer questions.
///
/// `PartialEq`/`Eq` exist for the host tests' `assert_eq!(parse(..), Err(..))`
/// style; nothing in the kernel compares whole blobs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Discovery {
    /// `binary_header::version_major` (0, 1 or 2).
    pub version_major: u16,
    /// `binary_header::version_minor`.
    pub version_minor: u16,
    /// `binary_header::binary_size`.
    pub binary_size: u16,
    /// Whole-binary checksum we verified against.
    pub binary_checksum: u16,
    /// `table_list` entries (7 for v1, `num_tables` for v2, capped at
    /// [`TOTAL_TABLES`]).
    pub tables: [TableInfo; TOTAL_TABLES],
    /// How many of [`Discovery::tables`] the header advertises: 7 on v1/v0
    /// (`TOTAL_TABLES`), `num_tables` on v2 (`discovery.h:81`).
    pub num_tables: usize,
    /// IP-discovery table's `version` field (`discovery.h:85-96`).
    pub ip_version: u16,
    /// IP-discovery table's `num_dies`.
    pub ip_num_dies: u16,
    /// `ip_discovery_header` version-4 flag: base addresses are 64-bit
    /// (`discovery.h:104-110`).
    pub base_addr_64_bit: bool,
    /// GC table's `table_id`, validated as [`GC_TABLE_ID`].
    pub gc_table_id: u32,
    /// GC table's `version_major`/`version_minor` (`discovery.h:186-191`).
    pub gc_version: (u16, u16),
    /// GC table's `size` field (u32 at header offset 12).
    pub gc_size: u32,
    /// Harvested blocks, walked until the `hw_id == 0` terminator.
    pub harvest: [HarvestEntry; MAX_HARVEST],
    /// How many [`Discovery::harvest`] entries are real.
    pub num_harvest: usize,
    /// Every IP the walk found, dies concatenated in order.
    pub ips: [IpEntry; MAX_IPS],
    /// How many [`Discovery::ips`] entries are real.
    pub num_ips: usize,
}

/// Byte-sum checksum, wrapping in `u16` — the exact arithmetic of
/// `amdgpu_discovery_calculate_checksum` (`amdgpu_discovery.c:481-489`).
#[must_use]
pub fn byte_sum(data: &[u8]) -> u16 {
    let mut checksum: u16 = 0;
    for &b in data {
        checksum = checksum.wrapping_add(u16::from(b));
    }
    checksum
}

/// Little-endian `u16` at `off`, or `None` if the slice is too short.
#[must_use]
pub fn le16(bin: &[u8], off: usize) -> Option<u16> {
    let bytes = bin.get(off..off + 2)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Little-endian `u32` at `off`, or `None` if the slice is too short.
#[must_use]
pub fn le32(bin: &[u8], off: usize) -> Option<u32> {
    let bytes = bin.get(off..off + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

impl Discovery {
    /// The GC block's discovered version, e.g. `(10, 3, 6)` on meow's Raphael
    /// (KFD reports `gfx_target_version 100306`, measured 2026-12-04;
    /// `docs/research/MEOW_RAPHAEL_KFD_READBACK_20261204.md`). `None` when no
    /// GC block is listed.
    #[must_use]
    pub fn gc_version(&self) -> Option<(u8, u8, u8)> {
        self.ip(GC_HWID, 0)
            .map(|ip| (ip.major, ip.minor, ip.revision))
    }

    /// The first listed instance of `hw_id` (any instance when
    /// `instance` is `None`).
    #[must_use]
    pub fn ip(&self, hw_id: u16, instance: u8) -> Option<&IpEntry> {
        self.ips[..self.num_ips]
            .iter()
            .find(|ip| ip.hw_id == hw_id && (instance == 0xFF || ip.instance == instance))
    }

    /// True when `(hw_id, instance)` is disabled, per the entry's own harvest
    /// bit or the harvest table (`amdgpu_discovery.c:924-960` walks the table;
    /// the per-IP bit is the version <= 2 path, `:859-922`).
    #[must_use]
    pub fn is_harvested(&self, hw_id: u16, instance: u8) -> bool {
        if let Some(ip) = self.ip(hw_id, instance) {
            if ip.harvest {
                return true;
            }
        }
        self.harvest[..self.num_harvest]
            .iter()
            .any(|h| h.hw_id == hw_id && h.instance == instance)
    }

    /// `table_info` for a table id, or `None` when the id is out of range or
    /// the header advertises fewer tables than the id.
    #[must_use]
    pub fn table_info(&self, id: usize) -> Option<TableInfo> {
        if id < self.num_tables {
            Some(self.tables[id])
        } else {
            None
        }
    }
}

/// Validate and parse a discovery binary.
///
/// The order is Linux's: signature, version, whole-binary checksum, the
/// per-table signature/checksum checks for the tables that have them, then the
/// die/IP walk and the harvest table.
/// `amdgpu_discovery.c:amdgpu_discovery_init` (`:748-797`) and
/// `:amdgpu_discovery_table_check` (`:641-717`).
pub fn parse(bin: &[u8]) -> Result<Discovery, DiscoveryError> {
    // 1. Length floor (`amdgpu_discovery.c:466-468`).
    if bin.len() < MIN_BINARY_LEN {
        return Err(DiscoveryError::TooSmall);
    }

    // 2. Binary signature (`amdgpu_discovery.c:509-515`).
    let signature = le32(bin, 0).ok_or(DiscoveryError::TooSmall)?;
    if signature != BINARY_SIGNATURE {
        return Err(DiscoveryError::BadSignature { got: signature });
    }

    // 3. Header version (`amdgpu_discovery.c:604-614`).
    let version_major = le16(bin, 4).ok_or(DiscoveryError::TooSmall)?;
    let version_minor = le16(bin, 6).ok_or(DiscoveryError::TooSmall)?;
    if version_major > 2 {
        return Err(DiscoveryError::BadVersion {
            major: version_major,
        });
    }

    // 4. Whole-binary checksum (`amdgpu_discovery.c:785-797`).
    let binary_checksum = le16(bin, 8).ok_or(DiscoveryError::TooSmall)?;
    let binary_size = le16(bin, 10).ok_or(DiscoveryError::TooSmall)?;
    if binary_size < MIN_BINARY_LEN as u16 || binary_size as usize > bin.len() {
        return Err(DiscoveryError::BinarySizeOverrun {
            binary_size,
            blob_len: bin.len(),
        });
    }
    let computed = byte_sum(
        bin.get(BINARY_CHECKSUM_OFFSET..usize::from(binary_size))
            .ok_or(DiscoveryError::BinarySizeOverrun {
                binary_size,
                blob_len: bin.len(),
            })?,
    );
    if computed != binary_checksum {
        return Err(DiscoveryError::BadBinaryChecksum {
            expected: binary_checksum,
            computed,
        });
    }

    // 5. Table list (`amdgpu_discovery.c:601-614`).
    let tables_off = if version_major == 2 {
        V2_TABLES_OFFSET
    } else {
        V1_TABLES_OFFSET
    };
    let num_tables: usize = if version_major == 2 {
        usize::from(le16(bin, 12).ok_or(DiscoveryError::TooSmall)?).min(TOTAL_TABLES)
    } else {
        TOTAL_TABLES
    };
    let mut tables = [TableInfo {
        offset: 0,
        checksum: 0,
        size: 0,
    }; TOTAL_TABLES];
    for (id, slot) in tables.iter_mut().enumerate() {
        if id >= num_tables {
            break;
        }
        let base = tables_off + id * 8;
        *slot = TableInfo {
            offset: le16(bin, base).ok_or(DiscoveryError::TooSmall)?,
            checksum: le16(bin, base + 2).ok_or(DiscoveryError::TooSmall)?,
            size: le16(bin, base + 4).ok_or(DiscoveryError::TooSmall)?,
        };
    }

    // 6. Per-table signature + checksum for the tables Linux checks
    //    (`amdgpu_discovery.c:641-717`). MALL/NPS/MEM_RESERVED are
    //    `check_table = false` upstream, so they are skipped here too.
    let mut gc_table_id = 0;
    let mut gc_version = (0u16, 0u16);
    let mut gc_size = 0;
    let mut ip_version = 0;
    let mut ip_num_dies = 0;
    let mut base_addr_64_bit = false;
    let mut die_offsets = [0u16; 16];

    for &table in &[
        TABLE_IP_DISCOVERY,
        TABLE_GC,
        TABLE_HARVEST_INFO,
        TABLE_VCN_INFO,
    ] {
        check_table(bin, &tables, table)?;
    }

    // 7. Read the IP-discovery header once the tables are trusted.
    let ip_off = tables[TABLE_IP_DISCOVERY].offset as usize;
    if ip_off != 0 {
        ip_version = le16(bin, ip_off + 4).ok_or(DiscoveryError::TableTruncated {
            table: TABLE_IP_DISCOVERY,
            offset: ip_off,
        })?;
        ip_num_dies = le16(bin, ip_off + 12).ok_or(DiscoveryError::TableTruncated {
            table: TABLE_IP_DISCOVERY,
            offset: ip_off,
        })?;
        // `die_info[16]` starts at header offset 14; the 64-bit flag is the
        // first byte of the trailing union (`discovery.h:98-110`).
        if ip_version >= 4 {
            base_addr_64_bit = bin.get(ip_off + 14 + 16 * 4).is_some_and(|b| b & 1 != 0);
        }
        let dies = (ip_num_dies as usize).min(16);
        for (i, slot) in die_offsets.iter_mut().enumerate().take(dies) {
            *slot = le16(bin, ip_off + 14 + i * 4 + 2).ok_or(DiscoveryError::TableTruncated {
                table: TABLE_IP_DISCOVERY,
                offset: ip_off,
            })?;
        }
    }

    // 8. Read the GC table header (validated above). The gc_info payload
    //    (SE/CU counts) is GPU-8 territory; the header is what a queue needs.
    let gc_off = tables[TABLE_GC].offset as usize;
    if gc_off != 0 {
        gc_table_id = le32(bin, gc_off).ok_or(DiscoveryError::TableTruncated {
            table: TABLE_GC,
            offset: gc_off,
        })?;
        gc_version = (
            le16(bin, gc_off + 4).ok_or(DiscoveryError::TableTruncated {
                table: TABLE_GC,
                offset: gc_off,
            })?,
            le16(bin, gc_off + 6).ok_or(DiscoveryError::TableTruncated {
                table: TABLE_GC,
                offset: gc_off,
            })?,
        );
        gc_size = le32(bin, gc_off + 12).ok_or(DiscoveryError::TableTruncated {
            table: TABLE_GC,
            offset: gc_off,
        })?;
    }

    // 9. Die/IP walk (`amdgpu_discovery.c:1835-1975`).
    let mut ips = [IpEntry {
        hw_id: 0,
        instance: 0,
        num_base_address: 0,
        major: 0,
        minor: 0,
        revision: 0,
        sub_revision: 0,
        variant: 0,
        harvest: false,
        base_address: [0; MAX_BASE_ADDRESSES],
    }; MAX_IPS];
    let mut num_ips = 0usize;
    let dies = (ip_num_dies as usize).min(16);
    for (i, &die_offset) in die_offsets.iter().enumerate().take(dies) {
        let die_off = die_offset as usize;
        let die_id = le16(bin, die_off).ok_or(DiscoveryError::TruncatedIps { at: die_off })?;
        if die_id != i as u16 {
            return Err(DiscoveryError::BadDieId {
                expected: i as u16,
                got: die_id,
            });
        }
        let num_ips_on_die =
            le16(bin, die_off + 2).ok_or(DiscoveryError::TruncatedIps { at: die_off })? as usize;
        let mut ip_off = die_off + 4;
        for _ in 0..num_ips_on_die {
            let entry = read_ip(bin, ip_off, ip_version, base_addr_64_bit)?;
            let stride = 8 + entry.num_base_address as usize * if base_addr_64_bit { 8 } else { 4 };
            if num_ips >= MAX_IPS {
                return Err(DiscoveryError::TooManyIps { count: num_ips });
            }
            ips[num_ips] = entry;
            num_ips += 1;
            ip_off += stride;
        }
    }

    // 10. Harvest table (`amdgpu_discovery.c:924-960`).
    let mut harvest = [HarvestEntry {
        hw_id: 0,
        instance: 0,
    }; MAX_HARVEST];
    let mut num_harvest = 0usize;
    let hv_off = tables[TABLE_HARVEST_INFO].offset as usize;
    if hv_off != 0 {
        for i in 0..HARVEST_TABLE_ENTRIES {
            let base = hv_off + 8 + i * 4;
            let hw_id = le16(bin, base).ok_or(DiscoveryError::TableTruncated {
                table: TABLE_HARVEST_INFO,
                offset: hv_off,
            })?;
            let instance = *bin.get(base + 2).ok_or(DiscoveryError::TableTruncated {
                table: TABLE_HARVEST_INFO,
                offset: hv_off,
            })?;
            if hw_id == 0 {
                break; // terminator (`amdgpu_discovery.c:944-948`)
            }
            if instance >= 32 {
                continue; // bogus instance (`amdgpu_discovery.c:950-954`)
            }
            if num_harvest >= MAX_HARVEST {
                break;
            }
            harvest[num_harvest] = HarvestEntry { hw_id, instance };
            num_harvest += 1;
        }
    }

    Ok(Discovery {
        version_major,
        version_minor,
        binary_size,
        binary_checksum,
        tables,
        num_tables,
        ip_version,
        ip_num_dies,
        base_addr_64_bit,
        gc_table_id,
        gc_version,
        gc_size,
        harvest,
        num_harvest,
        ips,
        num_ips,
    })
}

/// Linux's `amdgpu_discovery_table_check` for the four tables that carry
/// signatures (`amdgpu_discovery.c:641-717`). The per-table size comes from the
/// table's own header (fixed for the harvest table), and the skip condition is
/// `offset != 0 && table_size != 0` (`:710`).
fn check_table(
    bin: &[u8],
    tables: &[TableInfo; TOTAL_TABLES],
    table: usize,
) -> Result<(), DiscoveryError> {
    let info = tables.get(table).copied().unwrap_or(TableInfo {
        offset: 0,
        checksum: 0,
        size: 0,
    });
    let offset = info.offset as usize;
    if offset == 0 {
        return Ok(());
    }

    let (got, expected, size) = match table {
        TABLE_IP_DISCOVERY => {
            let signature =
                le32(bin, offset).ok_or(DiscoveryError::TableTruncated { table, offset })?;
            // ip_discovery_header: signature(4) version(2) size(2) ...
            let size = le16(bin, offset + 6)
                .ok_or(DiscoveryError::TableTruncated { table, offset })?
                as usize;
            (signature, DISCOVERY_TABLE_SIGNATURE, size)
        }
        TABLE_GC => {
            let id = le32(bin, offset).ok_or(DiscoveryError::TableTruncated { table, offset })?;
            let size = le32(bin, offset + 12)
                .ok_or(DiscoveryError::TableTruncated { table, offset })?
                as usize;
            (id, GC_TABLE_ID, size)
        }
        TABLE_HARVEST_INFO => {
            let signature =
                le32(bin, offset).ok_or(DiscoveryError::TableTruncated { table, offset })?;
            (signature, HARVEST_TABLE_SIGNATURE, HARVEST_TABLE_BYTES)
        }
        TABLE_VCN_INFO => {
            let id = le32(bin, offset).ok_or(DiscoveryError::TableTruncated { table, offset })?;
            let size = le32(bin, offset + 8)
                .ok_or(DiscoveryError::TableTruncated { table, offset })?
                as usize;
            (id, VCN_INFO_TABLE_ID, size)
        }
        _ => return Ok(()),
    };
    if size == 0 {
        return Ok(());
    }
    if got != expected {
        return Err(DiscoveryError::BadTableSignature {
            table,
            got,
            expected,
        });
    }
    let range = bin
        .get(offset..offset + size)
        .ok_or(DiscoveryError::TableTruncated { table, offset })?;
    let computed = byte_sum(range);
    if computed != info.checksum {
        return Err(DiscoveryError::BadTableChecksum {
            table,
            expected: info.checksum,
            computed,
        });
    }
    Ok(())
}

/// Read one IP entry at `off`, mirroring Linux's `struct ip_v4` walk
/// (`amdgpu_discovery.c:1901-1975`): the struct is version 3/4 shaped, and the
/// `sub_revision`/`variant` nibbles only exist from table version 3.
fn read_ip(
    bin: &[u8],
    off: usize,
    ip_version: u16,
    base_addr_64_bit: bool,
) -> Result<IpEntry, DiscoveryError> {
    let hw_id = le16(bin, off).ok_or(DiscoveryError::TruncatedIps { at: off })?;
    let instance = *bin
        .get(off + 2)
        .ok_or(DiscoveryError::TruncatedIps { at: off })?;
    let num_base_address = *bin
        .get(off + 3)
        .ok_or(DiscoveryError::TruncatedIps { at: off })?;
    let major = *bin
        .get(off + 4)
        .ok_or(DiscoveryError::TruncatedIps { at: off })?;
    let minor = *bin
        .get(off + 5)
        .ok_or(DiscoveryError::TruncatedIps { at: off })?;
    let revision = *bin
        .get(off + 6)
        .ok_or(DiscoveryError::TruncatedIps { at: off })?;
    let flags = *bin
        .get(off + 7)
        .ok_or(DiscoveryError::TruncatedIps { at: off })?;
    let (sub_revision, variant, harvest) = if ip_version >= 3 {
        (flags & 0x0f, flags >> 4, false)
    } else {
        (0, 0, flags & 0x01 != 0)
    };
    let mut base_address = [0u32; MAX_BASE_ADDRESSES];
    let count = (num_base_address as usize).min(MAX_BASE_ADDRESSES);
    for (k, slot) in base_address.iter_mut().enumerate().take(count) {
        *slot = if base_addr_64_bit {
            (le32(bin, off + 8 + k * 8).ok_or(DiscoveryError::TruncatedIps { at: off })? as u32)
                & 0x3fff_ffff
        } else {
            le32(bin, off + 8 + k * 4).ok_or(DiscoveryError::TruncatedIps { at: off })?
        };
    }
    Ok(IpEntry {
        hw_id,
        instance,
        num_base_address,
        major,
        minor,
        revision,
        sub_revision,
        variant,
        harvest,
        base_address,
    })
}
