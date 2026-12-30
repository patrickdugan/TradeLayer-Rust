// Checkpoint support compiled *inside* registry.rs so private state stays private.
// CRC32 is an accidental-corruption check, never a signature or proof.
use crate::codec::{verify_crc, with_crc, Cursor};

const MAX_ENTRIES: usize = 100_000;
const REGISTRY_MAGIC: &[u8; 5] = b"TLRG\x01";
/// Written only by registries with `ZkVerifyV1` on; v1 bytes stay unchanged for every other one.
const REGISTRY_MAGIC_ZK: &[u8; 5] = b"TLRG\x02";
/// Written only when some type-36 program carries z0 pins or a statement key: the v2 body plus each
/// program's extension and the consumed statement keys. v2 bytes stay unchanged otherwise.
const REGISTRY_MAGIC_ZK_EXT: &[u8; 5] = b"TLRG\x03";
/// Written only when one or more Slot 0x01 Keccak-WHIR vaults exist or `next_vault_seq_id != 1`.
/// Persists `next_vault_seq_id` and each vault's sequential `seq_id`. Earlier v1/v2/v3 bytes stay
/// byte-identical when `zk_slot01_vaults.is_empty() && next_vault_seq_id == 1`.
const REGISTRY_MAGIC_ZK_SLOT01: &[u8; 5] = b"TLRG\x05";
/// Written only when one or more Slot 0x02 FlashProve serving escrows exist or
/// `next_escrow_seq_id != 1`. Preserves byte-identical v1/v2/v3/v5 bytes otherwise.
const REGISTRY_MAGIC_ZK_SLOT02: &[u8; 5] = b"TLRG\x06";
/// Written only when one or more Slot 0x04 bonded pure-BTC orders exist,
/// `next_btc_order_seq_id != 1`, or any payment nullifier was consumed.
/// Preserves byte-identical v1/v2/v3/v5/v6 bytes otherwise.
const REGISTRY_MAGIC_ZK_SLOT04: &[u8; 5] = b"TLRG\x07";
/// Written only when one or more Slot 0x05 CompactRSI challenges/claims exist,
/// `next_rsi_challenge_seq_id != 1`, or any RSI peak nullifier was consumed.
/// Preserves byte-identical v1..v7 bytes otherwise.
const REGISTRY_MAGIC_ZK_SLOT05: &[u8; 5] = b"TLRG\x08";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrySnapshotError {
    Invalid(&'static str),
}

impl core::fmt::Display for RegistrySnapshotError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for RegistrySnapshotError {}

fn err(field: &'static str) -> RegistrySnapshotError {
    RegistrySnapshotError::Invalid(field)
}
fn put_u32(dst: &mut Vec<u8>, value: usize) -> Result<(), RegistrySnapshotError> {
    let value = u32::try_from(value).map_err(|_| err("entry count overflow"))?;
    dst.extend_from_slice(&value.to_be_bytes());
    Ok(())
}
fn put_text(dst: &mut Vec<u8>, value: &str) -> Result<(), RegistrySnapshotError> {
    let length = u16::try_from(value.len()).map_err(|_| err("text too long"))?;
    dst.extend_from_slice(&length.to_be_bytes());
    dst.extend_from_slice(value.as_bytes());
    Ok(())
}
fn put_account(dst: &mut Vec<u8>, account: &AccountId) -> Result<(), RegistrySnapshotError> {
    put_text(dst, account.as_str())
}
fn put_optional_height(dst: &mut Vec<u8>, value: Option<u64>) {
    match value {
        None => dst.push(0),
        Some(height) => {
            dst.push(1);
            dst.extend_from_slice(&height.to_be_bytes());
        }
    }
}
fn read_count(reader: &mut Cursor<'_>) -> Result<usize, RegistrySnapshotError> {
    let n = reader.u32().map_err(|_| err("entry count truncated"))? as usize;
    if n > MAX_ENTRIES {
        return Err(err("entry count exceeds limit"));
    }
    Ok(n)
}
fn read_text(
    reader: &mut Cursor<'_>,
    max: usize,
    allow_empty: bool,
) -> Result<String, RegistrySnapshotError> {
    let size = u16::from_be_bytes(
        reader
            .fixed::<2>()
            .map_err(|_| err("text length truncated"))?,
    ) as usize;
    if size > max || (!allow_empty && size == 0) {
        return Err(err("text length out of bounds"));
    }
    let value = reader.take(size).map_err(|_| err("text truncated"))?;
    if !value.iter().all(|b| (0x20..=0x7e).contains(b)) {
        return Err(err("nonprintable registry text"));
    }
    Ok(core::str::from_utf8(value)
        .map_err(|_| err("utf8 registry text"))?
        .to_owned())
}
fn read_account(reader: &mut Cursor<'_>) -> Result<AccountId, RegistrySnapshotError> {
    let value = read_text(reader, crate::ledger::MAX_ACCOUNT_BYTES, false)?;
    AccountId::try_from(value.as_str()).map_err(|_| err("invalid account"))
}
fn read_flag(reader: &mut Cursor<'_>) -> Result<bool, RegistrySnapshotError> {
    match reader.u8().map_err(|_| err("flag truncated"))? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(err("noncanonical flag")),
    }
}
fn read_optional_height(reader: &mut Cursor<'_>) -> Result<Option<u64>, RegistrySnapshotError> {
    if read_flag(reader)? {
        Ok(Some(reader.u64().map_err(|_| err("height truncated"))?))
    } else {
        Ok(None)
    }
}
fn read_quote(reader: &mut Cursor<'_>) -> Result<Option<OracleQuote>, RegistrySnapshotError> {
    if !read_flag(reader)? {
        return Ok(None);
    }
    let price_1e4 = reader.u128().map_err(|_| err("price truncated"))?;
    let mut prices = [None; 3];
    for price in &mut prices {
        if read_flag(reader)? {
            *price = Some(reader.u128().map_err(|_| err("optional quote truncated"))?);
        }
    }
    let height = reader.u64().map_err(|_| err("quote height truncated"))?;
    if price_1e4 == 0 || height == 0 || prices.iter().flatten().any(|p| *p == 0) {
        return Err(err("invalid quote"));
    }
    if let (Some(high), Some(low)) = (prices[0], prices[1]) {
        if high < low {
            return Err(err("inverted quote range"));
        }
    }
    Ok(Some(OracleQuote {
        price_1e4,
        high_1e4: prices[0],
        low_1e4: prices[1],
        close_1e4: prices[2],
        height,
    }))
}
fn put_quote(dst: &mut Vec<u8>, quote: &Option<OracleQuote>) {
    match quote {
        None => dst.push(0),
        Some(q) => {
            dst.push(1);
            dst.extend_from_slice(&q.price_1e4.to_be_bytes());
            for price in [q.high_1e4, q.low_1e4, q.close_1e4] {
                match price {
                    None => dst.push(0),
                    Some(p) => {
                        dst.push(1);
                        dst.extend_from_slice(&p.to_be_bytes());
                    }
                }
            }
            dst.extend_from_slice(&q.height.to_be_bytes());
        }
    }
}

impl Registry {
    /// The external chain config must supply the protocol admin when restoring.
    pub fn protocol_admin(&self) -> &AccountId {
        &self.protocol_admin
    }

    pub fn is_processed(&self, txid: TxId) -> bool {
        self.processed.contains(&txid)
    }

    pub fn snapshot_bytes(&self) -> Result<Vec<u8>, RegistrySnapshotError> {
        let has_slot01 = !self.zk_slot01_vaults.is_empty() || self.next_vault_seq_id != 1;
        let has_slot02 = !self.zk_slot02_escrows.is_empty() || self.next_escrow_seq_id != 1;
        let has_slot04 = !self.zk_slot04_orders.is_empty()
            || self.next_btc_order_seq_id != 1
            || !self.zk_slot04_consumed_nullifiers.is_empty();
        let has_slot05 = !self.zk_slot05_challenges.is_empty()
            || !self.zk_slot05_claims.is_empty()
            || self.next_rsi_challenge_seq_id != 1
            || !self.zk_slot05_consumed_nullifiers.is_empty();
        let zk_extended = self.zk_fee.is_some() && self.zk_extended();
        let mut out = if has_slot05 {
            REGISTRY_MAGIC_ZK_SLOT05.to_vec()
        } else if has_slot04 {
            REGISTRY_MAGIC_ZK_SLOT04.to_vec()
        } else if has_slot02 {
            REGISTRY_MAGIC_ZK_SLOT02.to_vec()
        } else if has_slot01 {
            REGISTRY_MAGIC_ZK_SLOT01.to_vec()
        } else if zk_extended {
            REGISTRY_MAGIC_ZK_EXT.to_vec()
        } else if self.zk_fee.is_some() {
            REGISTRY_MAGIC_ZK.to_vec()
        } else {
            REGISTRY_MAGIC.to_vec()
        };
        put_account(&mut out, &self.protocol_admin)?;
        for activation in &self.activations {
            match activation {
                None => out.push(0),
                Some(activation) => {
                    out.push(1);
                    out.extend_from_slice(&activation.height.to_be_bytes());
                    out.extend_from_slice(&activation.code_hash);
                }
            }
        }
        out.extend_from_slice(&self.next_whitelist_id.to_be_bytes());
        out.extend_from_slice(&self.next_oracle_id.to_be_bytes());
        put_u32(&mut out, self.whitelists.len())?;
        for (id, item) in &self.whitelists {
            out.extend_from_slice(&id.to_be_bytes());
            put_account(&mut out, &item.admin)?;
            put_account(&mut out, &item.backup)?;
            put_text(&mut out, &item.name)?;
            put_text(&mut out, &item.url)?;
            put_text(&mut out, &item.description)?;
        }
        put_u32(&mut out, self.attestations.len())?;
        for ((list, account), att) in &self.attestations {
            out.extend_from_slice(&list.to_be_bytes());
            put_account(&mut out, account)?;
            put_text(&mut out, &att.metadata)?;
            out.extend_from_slice(&att.issued_height.to_be_bytes());
            out.extend_from_slice(&att.updated_height.to_be_bytes());
            out.push(u8::from(att.active));
        }
        put_u32(&mut out, self.oracles.len())?;
        for (id, item) in &self.oracles {
            out.extend_from_slice(&id.to_be_bytes());
            put_account(&mut out, &item.admin)?;
            put_account(&mut out, &item.backup)?;
            put_text(&mut out, &item.ticker)?;
            put_text(&mut out, &item.url)?;
            out.extend_from_slice(&item.lag.to_be_bytes());
            out.push(u8::from(item.closed));
            put_quote(&mut out, &item.latest);
        }
        put_optional_height(&mut out, self.last_height);
        put_u32(&mut out, self.processed.len())?;
        for id in &self.processed {
            out.extend_from_slice(&id.as_bytes());
        }
        if has_slot05 {
            if self.zk_fee.is_some() {
                out.push(1);
                self.put_zk_section(&mut out, true)?;
            } else {
                out.push(0);
            }
            if has_slot01 {
                out.push(1);
                self.put_slot01_vaults(&mut out)?;
            } else {
                out.push(0);
            }
            if has_slot02 {
                out.push(1);
                self.put_slot02_escrows(&mut out)?;
            } else {
                out.push(0);
            }
            if has_slot04 {
                out.push(1);
                self.put_slot04_orders(&mut out)?;
            } else {
                out.push(0);
            }
            self.put_slot05_challenges(&mut out)?;
        } else if has_slot04 {
            if self.zk_fee.is_some() {
                out.push(1);
                self.put_zk_section(&mut out, true)?;
            } else {
                out.push(0);
            }
            if has_slot01 {
                out.push(1);
                self.put_slot01_vaults(&mut out)?;
            } else {
                out.push(0);
            }
            if has_slot02 {
                out.push(1);
                self.put_slot02_escrows(&mut out)?;
            } else {
                out.push(0);
            }
            self.put_slot04_orders(&mut out)?;
        } else if has_slot02 {
            if self.zk_fee.is_some() {
                out.push(1);
                self.put_zk_section(&mut out, true)?;
            } else {
                out.push(0);
            }
            if has_slot01 {
                out.push(1);
                self.put_slot01_vaults(&mut out)?;
            } else {
                out.push(0);
            }
            self.put_slot02_escrows(&mut out)?;
        } else if has_slot01 {
            if self.zk_fee.is_some() {
                out.push(1);
                self.put_zk_section(&mut out, true)?;
            } else {
                out.push(0);
            }
            self.put_slot01_vaults(&mut out)?;
        } else if self.zk_fee.is_some() {
            self.put_zk_section(&mut out, zk_extended)?;
        }
        with_crc(out).map_err(|_| err("registry snapshot too large"))
    }

    /// Restore only from data bound to the independently configured admin.
    /// Full canonical re-serialization rejects duplicate keys and altered encodings.
    pub fn from_snapshot_bytes(
        bytes: &[u8],
        expected_admin: &AccountId,
    ) -> Result<Self, RegistrySnapshotError> {
        let data = verify_crc(bytes).map_err(|_| err("registry checksum or size"))?;
        let mut r = Cursor::new(data);
        let magic = r
            .fixed::<5>()
            .map_err(|_| err("registry magic truncated"))?;
        let (zk, zk_extended, has_slot01, has_slot02, has_slot04, has_slot05) =
            if magic == *REGISTRY_MAGIC_ZK_SLOT05 {
                (false, false, false, false, false, true)
            } else if magic == *REGISTRY_MAGIC_ZK_SLOT04 {
                (false, false, false, false, true, false)
            } else if magic == *REGISTRY_MAGIC_ZK_SLOT02 {
                (false, false, false, true, false, false)
            } else if magic == *REGISTRY_MAGIC_ZK_SLOT01 {
                (false, false, true, false, false, false)
            } else if magic == *REGISTRY_MAGIC_ZK_EXT {
                (true, true, false, false, false, false)
            } else if magic == *REGISTRY_MAGIC_ZK {
                (true, false, false, false, false, false)
            } else if magic == *REGISTRY_MAGIC {
                (false, false, false, false, false, false)
            } else {
                return Err(err("wrong registry magic"));
            };
        if &read_account(&mut r)? != expected_admin {
            return Err(err("registry admin mismatch"));
        }
        let mut state = Self::new(expected_admin.clone());
        for idx in 0..36 {
            if read_flag(&mut r)? {
                let height = r.u64().map_err(|_| err("activation height truncated"))?;
                let code_hash = r
                    .fixed::<32>()
                    .map_err(|_| err("activation hash truncated"))?;
                if height == 0 || idx == 34 {
                    return Err(err("invalid activation"));
                }
                state.activations[idx] = Some(Activation { height, code_hash });
            }
        }
        state.next_whitelist_id = r.u32().map_err(|_| err("next whitelist id truncated"))?;
        state.next_oracle_id = r.u32().map_err(|_| err("next oracle id truncated"))?;
        for _ in 0..read_count(&mut r)? {
            let id = r.u32().map_err(|_| err("whitelist id truncated"))?;
            let item = Whitelist {
                admin: read_account(&mut r)?,
                backup: read_account(&mut r)?,
                name: read_text(&mut r, MAX_NAME_BYTES, false)?,
                url: read_text(&mut r, MAX_URL_BYTES, true)?,
                description: read_text(&mut r, MAX_METADATA_BYTES, true)?,
            };
            if id == 0 || state.whitelists.insert(id, item).is_some() {
                return Err(err("invalid whitelist id"));
            }
        }
        for _ in 0..read_count(&mut r)? {
            let list_id = r.u32().map_err(|_| err("attestation list truncated"))?;
            let subject = read_account(&mut r)?;
            let metadata = read_text(&mut r, MAX_METADATA_BYTES, true)?;
            let issued_height = r
                .u64()
                .map_err(|_| err("attestation issue height truncated"))?;
            let updated_height = r
                .u64()
                .map_err(|_| err("attestation update height truncated"))?;
            let active = read_flag(&mut r)?;
            if !state.whitelists.contains_key(&list_id)
                || issued_height == 0
                || updated_height < issued_height
            {
                return Err(err("invalid attestation"));
            }
            if state
                .attestations
                .insert(
                    (list_id, subject),
                    Attestation {
                        metadata,
                        issued_height,
                        updated_height,
                        active,
                    },
                )
                .is_some()
            {
                return Err(err("duplicate attestation"));
            }
        }
        for _ in 0..read_count(&mut r)? {
            let id = r.u32().map_err(|_| err("oracle id truncated"))?;
            let item = Oracle {
                admin: read_account(&mut r)?,
                backup: read_account(&mut r)?,
                ticker: read_text(&mut r, MAX_NAME_BYTES, false)?,
                url: read_text(&mut r, MAX_URL_BYTES, true)?,
                lag: r.u32().map_err(|_| err("oracle lag truncated"))?,
                closed: read_flag(&mut r)?,
                latest: read_quote(&mut r)?,
            };
            if id == 0 || item.lag == 0 || state.oracles.insert(id, item).is_some() {
                return Err(err("invalid oracle"));
            }
        }
        state.last_height = read_optional_height(&mut r)?;
        for _ in 0..read_count(&mut r)? {
            let txid = TxId::from_bytes(
                r.fixed::<32>()
                    .map_err(|_| err("processed txid truncated"))?,
            );
            if !state.processed.insert(txid) {
                return Err(err("duplicate processed id"));
            }
        }
        if has_slot05 {
            if read_flag(&mut r)? {
                state.read_zk_section(&mut r, true)?;
            }
            if read_flag(&mut r)? {
                state.read_slot01_vaults(&mut r)?;
            }
            if read_flag(&mut r)? {
                state.read_slot02_escrows(&mut r)?;
            }
            if read_flag(&mut r)? {
                state.read_slot04_orders(&mut r)?;
            }
            state.read_slot05_challenges(&mut r)?;
        } else if has_slot04 {
            if read_flag(&mut r)? {
                state.read_zk_section(&mut r, true)?;
            }
            if read_flag(&mut r)? {
                state.read_slot01_vaults(&mut r)?;
            }
            if read_flag(&mut r)? {
                state.read_slot02_escrows(&mut r)?;
            }
            state.read_slot04_orders(&mut r)?;
        } else if has_slot02 {
            if read_flag(&mut r)? {
                state.read_zk_section(&mut r, true)?;
            }
            if read_flag(&mut r)? {
                state.read_slot01_vaults(&mut r)?;
            }
            state.read_slot02_escrows(&mut r)?;
        } else if has_slot01 {
            if read_flag(&mut r)? {
                state.read_zk_section(&mut r, true)?;
            }
            state.read_slot01_vaults(&mut r)?;
        } else if zk {
            state.read_zk_section(&mut r, zk_extended)?;
            // v3 exactly when some program is extended, so each state has one encoding.
            if zk_extended != state.zk_extended() {
                return Err(err("registry zk snapshot version"));
            }
        }
        r.end().map_err(|_| err("trailing registry data"))?;
        let max_whitelist = state.whitelists.keys().next_back().copied().unwrap_or(0);
        let max_oracle = state.oracles.keys().next_back().copied().unwrap_or(0);
        if state.next_whitelist_id <= max_whitelist
            || state.next_oracle_id <= max_oracle
            || state.next_whitelist_id == 0
            || state.next_oracle_id == 0
        {
            return Err(err("noncanonical next id"));
        }
        let latest = state.last_height.unwrap_or(0);
        if (state.processed_count() > 0 && latest == 0)
            || state
                .activations
                .iter()
                .flatten()
                .any(|a| a.height > latest)
            || state
                .attestations
                .values()
                .any(|a| a.updated_height > latest)
            || state
                .oracles
                .values()
                .filter_map(|o| o.latest.as_ref())
                .any(|q| q.height > latest)
        {
            return Err(err("registry history extends beyond tip"));
        }
        if !state.zk_history_consistent(latest) {
            return Err(err("zk history extends beyond tip"));
        }
        if state.snapshot_bytes()? != bytes {
            return Err(err("noncanonical registry encoding"));
        }
        Ok(state)
    }
}
