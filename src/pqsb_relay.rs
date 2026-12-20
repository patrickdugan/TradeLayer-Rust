//! Direct-to-Miner Submission Interface, TRUC v3 Channel Rollover Relay, and
//! Retry-Safe OTS / Mempool-Leak Guard for TradeLayer-Rust.
//!
//! Boundary discipline:
//! - Bare PQSB-Legacy `Commit` and `Withdraw` transactions (`nVersion = 2`,
//!   ~10.1–11.8 kB > 10 kvB TRUC v3 limit) are non-standard under default Bitcoin
//!   Core relay policy and MUST submit strictly to cooperating miners (MARA
//!   Slipstream HTTP API, private mining pool RPC, or regtest direct-miner RPC)
//!   — NEVER to the public P2P mempool. Fee bumping happens via an `nVersion = 2`
//!   CPFP child spending the keyed P2WPKH change output (e.g. `vout[2]`) or an
//!   extra fee input at `vin[1]`, never by RBF-replacing the PQSB spend.
//! - Compact 2-of-2 P2WSH `C_i -> C_{i+1}` channel rollovers use TRUC
//!   `nVersion = 3` with a tail BIP-433 P2A (`0x51024e73`) anchor and may route
//!   either through private-miner relay (`private_relay_rollovers = true`,
//!   hiding ephemeral pubkeys from the public mempool) or standard public relay
//!   with 1P1C P2A CPFP packages (`submitpackage`).
//!
//! Zero external crates (`std::net` HTTP/1.1 only), `#![forbid(unsafe_code)]`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use crate::admission::{AdmissionNetwork, ParentOutpoint};
use crate::hash256::sha256;
use crate::pqsb_channel_rollover::{PQSB_CUSTODY_TX_VERSION, ROLLOVER_TRUC_TX_VERSION};
use crate::pqsb_vault::{
    hex_lower, is_p2a_script, verify_bare_pqsb_legacy_cosig_for_network, PqsbScriptError,
    SEQ_BIP68_DISABLE,
};
use crate::read_only::inspect_transaction;

pub const MAX_RELAY_RESPONSE_BYTES: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayEndpointPolicy {
    LoopbackOnly,
    /// Required for non-loopback endpoints (use over TLS reverse proxy or private VPN).
    ExplicitRemoteOptIn,
}

#[derive(Clone)]
pub struct RelayAuth {
    header_value: String,
}

impl RelayAuth {
    pub fn bearer(token: &str) -> Result<Self, RelayError> {
        if token.is_empty() || token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(RelayError::InvalidConfig("malformed bearer token"));
        }
        Ok(Self {
            header_value: format!("Bearer {token}"),
        })
    }

    pub fn basic_encoded(base64_user_pass: &str) -> Result<Self, RelayError> {
        if base64_user_pass.is_empty() || base64_user_pass.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(RelayError::InvalidConfig("malformed basic auth"));
        }
        Ok(Self {
            header_value: format!("Basic {base64_user_pass}"),
        })
    }

    pub fn basic_user_pass(user: &str, pass: &str) -> Result<Self, RelayError> {
        let combined = format!("{user}:{pass}");
        Self::basic_encoded(&base64_encode(combined.as_bytes()))
    }

    fn as_header(&self) -> &str {
        &self.header_value
    }
}

impl core::fmt::Debug for RelayAuth {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("RelayAuth(<redacted>)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayError {
    InvalidConfig(&'static str),
    NonLoopbackRefused,
    PublicMempoolForbidden,
    LocalVerificationFailed(PqsbScriptError),
    PqsbRequiresVersion2 {
        got: i32,
    },
    SequenceRelativeLockRisk {
        sequence: u32,
    },
    RolloverRequiresTrucV3 {
        got: i32,
    },
    InvalidCpfpChild(&'static str),
    OtsMutatedSpendRefused {
        original_txid_display: [u8; 32],
        attempted_txid_display: [u8; 32],
    },
    VaultQuarantined,
    Transport(String),
    HttpStatus {
        status: u16,
        body: String,
    },
    RejectedByMiner(String),
}

impl core::fmt::Display for RelayError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for RelayError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinerSubmissionReceipt {
    pub backend: String,
    pub parent_txid_hex: String,
    pub cpfp_child_txid_hex: Option<String>,
    pub accepted: bool,
    pub miner_reference: String,
    pub attempt_number: u32,
}

/// Abstract direct-to-miner submission backend (MARA Slipstream, private pool RPC,
/// or regtest block-template / `-acceptnonstdtxn=1` miner). Public-mempool relays
/// MUST return `exposes_to_public_mempool() == true` so PQSB submission refuses them.
pub trait DirectMinerRelay {
    fn backend_name(&self) -> &str;
    fn exposes_to_public_mempool(&self) -> bool {
        false
    }
    fn submit_package(&self, raw_txs: &[Vec<u8>]) -> Result<MinerSubmissionReceipt, RelayError>;
}

// ---------------------------------------------------------------------------
// MARA Slipstream Direct-to-Miner HTTP Client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MaraSlipstreamClient {
    addr: SocketAddr,
    host_header: String,
    path: String,
    auth: Option<RelayAuth>,
    timeout: Duration,
}

impl MaraSlipstreamClient {
    pub fn new(
        addr: SocketAddr,
        host_header: String,
        path: String,
        auth: Option<RelayAuth>,
        policy: RelayEndpointPolicy,
    ) -> Result<Self, RelayError> {
        if policy == RelayEndpointPolicy::LoopbackOnly && !addr.ip().is_loopback() {
            return Err(RelayError::NonLoopbackRefused);
        }
        if !path.starts_with('/') || path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(RelayError::InvalidConfig("invalid HTTP path"));
        }
        Ok(Self {
            addr,
            host_header,
            path,
            auth,
            timeout: Duration::from_secs(15),
        })
    }
}

impl DirectMinerRelay for MaraSlipstreamClient {
    fn backend_name(&self) -> &str {
        "mara-slipstream-direct"
    }

    fn exposes_to_public_mempool(&self) -> bool {
        false
    }

    fn submit_package(&self, raw_txs: &[Vec<u8>]) -> Result<MinerSubmissionReceipt, RelayError> {
        if raw_txs.is_empty() {
            return Err(RelayError::InvalidConfig("empty package"));
        }
        let hex_items: Vec<String> = raw_txs
            .iter()
            .map(|t| format!("\"{}\"", hex_lower(t)))
            .collect();
        let body = if raw_txs.len() == 1 {
            format!("{{\"tx_hex\":{},\"private_direct\":true}}", hex_items[0])
        } else {
            format!(
                "{{\"package\":[{}],\"private_direct\":true}}",
                hex_items.join(",")
            )
        };
        let (status, resp_body) = http_post_json(
            self.addr,
            &self.host_header,
            &self.path,
            self.auth.as_ref(),
            &body,
            self.timeout,
        )?;
        if !(200..300).contains(&status) {
            return Err(RelayError::HttpStatus {
                status,
                body: resp_body,
            });
        }
        let parent_txid_hex = txid_display_hex(&raw_txs[0]).unwrap_or_default();
        let cpfp_child_txid_hex = raw_txs.get(1).and_then(|raw| txid_display_hex(raw));
        Ok(MinerSubmissionReceipt {
            backend: self.backend_name().to_owned(),
            parent_txid_hex,
            cpfp_child_txid_hex,
            accepted: true,
            miner_reference: resp_body.trim().to_owned(),
            attempt_number: 1,
        })
    }
}

// ---------------------------------------------------------------------------
// Private Pool / Direct Block-Template / Regtest Miner JSON-RPC Client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivatePoolRpcMethod {
    /// Direct block-template mining: `generateblock(miner_addr, [tx_hex...])`
    GenerateBlock,
    /// Private pool non-standard package RPC: `submitnonstandardpackage([tx_hex...])`
    SubmitNonstandardPackage,
    /// Bitcoin Core package RPC (used for TRUC v3 + P2A 1P1C or regtest `-acceptnonstdtxn=1`): `submitpackage([tx_hex...])`
    SubmitPackage,
    /// Regtest private miner pickup (`bitcoind -regtest -acceptnonstdtxn=1`): `sendrawtransaction(tx_hex)` per tx
    RegtestAcceptNonstdMempool,
}

#[derive(Debug, Clone)]
pub struct PrivatePoolRpcClient {
    addr: SocketAddr,
    auth: RelayAuth,
    method: PrivatePoolRpcMethod,
    miner_address: Option<String>,
    exposes_public: bool,
    timeout: Duration,
}

impl PrivatePoolRpcClient {
    pub fn new(
        addr: SocketAddr,
        auth: RelayAuth,
        method: PrivatePoolRpcMethod,
        miner_address: Option<String>,
        policy: RelayEndpointPolicy,
    ) -> Result<Self, RelayError> {
        if policy == RelayEndpointPolicy::LoopbackOnly && !addr.ip().is_loopback() {
            return Err(RelayError::NonLoopbackRefused);
        }
        if method == PrivatePoolRpcMethod::GenerateBlock && miner_address.is_none() {
            return Err(RelayError::InvalidConfig(
                "GenerateBlock requires miner_address",
            ));
        }
        Ok(Self {
            addr,
            auth,
            method,
            miner_address,
            exposes_public: false,
            timeout: Duration::from_secs(30),
        })
    }

    /// Marks this RPC client as a public P2P mempool relay (usable for standard
    /// TRUC v3 P2WSH rollovers, refused by `SafeDirectMinerSubmitter` for bare PQSB).
    pub fn with_public_mempool_exposure(mut self, exposes_public: bool) -> Self {
        self.exposes_public = exposes_public;
        self
    }

    /// Raw JSON-RPC call helper for regtest/private-pool orchestration.
    pub fn rpc_call(&self, method: &str, params_json: &str) -> Result<String, RelayError> {
        let body = format!(
            "{{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"{method}\",\"params\":{params_json}}}"
        );
        let (status, resp_body) = http_post_json(
            self.addr,
            &self.addr.to_string(),
            "/",
            Some(&self.auth),
            &body,
            self.timeout,
        )?;
        if status != 200 {
            return Err(RelayError::HttpStatus {
                status,
                body: resp_body,
            });
        }
        if resp_body.contains("\"error\":{") {
            return Err(RelayError::RejectedByMiner(resp_body));
        }
        Ok(resp_body)
    }
}

impl DirectMinerRelay for PrivatePoolRpcClient {
    fn backend_name(&self) -> &str {
        match self.method {
            PrivatePoolRpcMethod::GenerateBlock => "private-pool-generateblock",
            PrivatePoolRpcMethod::SubmitNonstandardPackage => "private-pool-nonstandard-pkg",
            PrivatePoolRpcMethod::SubmitPackage => "private-pool-submitpackage",
            PrivatePoolRpcMethod::RegtestAcceptNonstdMempool => "regtest-direct-miner-mempool",
        }
    }

    fn exposes_to_public_mempool(&self) -> bool {
        self.exposes_public
    }

    fn submit_package(&self, raw_txs: &[Vec<u8>]) -> Result<MinerSubmissionReceipt, RelayError> {
        if raw_txs.is_empty() {
            return Err(RelayError::InvalidConfig("empty package"));
        }
        let hex_arr: Vec<String> = raw_txs
            .iter()
            .map(|t| format!("\"{}\"", hex_lower(t)))
            .collect();
        let resp_body = match self.method {
            PrivatePoolRpcMethod::GenerateBlock => {
                let addr = self.miner_address.as_deref().unwrap_or_default();
                self.rpc_call(
                    "generateblock",
                    &format!("[\"{addr}\",[{}]]", hex_arr.join(",")),
                )?
            }
            PrivatePoolRpcMethod::SubmitNonstandardPackage => self.rpc_call(
                "submitnonstandardpackage",
                &format!("[[{}]]", hex_arr.join(",")),
            )?,
            PrivatePoolRpcMethod::SubmitPackage => {
                let resp = self.rpc_call("submitpackage", &format!("[[{}]]", hex_arr.join(",")))?;
                if !resp.contains("\"package_msg\":\"success\"") {
                    return Err(RelayError::RejectedByMiner(resp));
                }
                resp
            }
            PrivatePoolRpcMethod::RegtestAcceptNonstdMempool => {
                if raw_txs.len() > 1 {
                    let resp =
                        self.rpc_call("submitpackage", &format!("[[{}]]", hex_arr.join(",")))?;
                    if !resp.contains("\"package_msg\":\"success\"") {
                        return Err(RelayError::RejectedByMiner(resp));
                    }
                    resp
                } else {
                    self.rpc_call("sendrawtransaction", &format!("[{},0]", hex_arr[0]))?
                }
            }
        };
        let parent_txid_hex = txid_display_hex(&raw_txs[0]).unwrap_or_default();
        let cpfp_child_txid_hex = raw_txs.get(1).and_then(|raw| txid_display_hex(raw));
        Ok(MinerSubmissionReceipt {
            backend: self.backend_name().to_owned(),
            parent_txid_hex,
            cpfp_child_txid_hex,
            accepted: true,
            miner_reference: resp_body.trim().to_owned(),
            attempt_number: 1,
        })
    }
}

// ---------------------------------------------------------------------------
// Retry-Safe OTS & Mempool-Leak Guard Wrapper
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmissionJournalEntry {
    Active {
        spend_txid_display: [u8; 32],
        raw_parent_sha256: [u8; 32],
        attempts: u32,
    },
    Quarantined {
        original_txid_display: [u8; 32],
        conflicting_txid_display: [u8; 32],
    },
}

/// Wraps any `DirectMinerRelay` with strict OTS retry safety, pre-flight bare
/// PQSB-Legacy verification (`nVersion = 2`, BIP-68 disabled), CPFP child checks,
/// and public-mempool denial.
pub struct SafeDirectMinerSubmitter<R: DirectMinerRelay> {
    network: AdmissionNetwork,
    relay: R,
    journal: BTreeMap<([u8; 32], ParentOutpoint), SubmissionJournalEntry>,
}

impl<R: DirectMinerRelay> SafeDirectMinerSubmitter<R> {
    pub fn new(network: AdmissionNetwork, relay: R) -> Result<Self, RelayError> {
        if relay.exposes_to_public_mempool() {
            return Err(RelayError::PublicMempoolForbidden);
        }
        Ok(Self {
            network,
            relay,
            journal: BTreeMap::new(),
        })
    }

    pub fn relay(&self) -> &R {
        &self.relay
    }

    pub fn journal_entry(
        &self,
        vault_digest: [u8; 32],
        outpoint: ParentOutpoint,
    ) -> Option<&SubmissionJournalEntry> {
        self.journal.get(&(vault_digest, outpoint))
    }

    /// Submits a bare PQSB-Legacy funding transaction directly to the miner
    /// (bypassing public mempool).
    pub fn submit_funding_tx(
        &self,
        raw_funding_tx: &[u8],
    ) -> Result<MinerSubmissionReceipt, RelayError> {
        if self.relay.exposes_to_public_mempool() {
            return Err(RelayError::PublicMempoolForbidden);
        }
        let _ = inspect_transaction(raw_funding_tx)
            .map_err(|e| RelayError::LocalVerificationFailed(e.into()))?;
        self.relay.submit_package(&[raw_funding_tx.to_vec()])
    }

    /// Verifies and submits a bare PQSB-Legacy spend transaction (`nVersion = 2`,
    /// optionally accompanied by an `nVersion = 2` CPFP child spending the parent's
    /// keyed P2WPKH change output) directly to a private miner.
    ///
    /// Retry safety:
    /// - Re-submitting the EXACT bit-identical parent tx (even with a newer,
    ///   higher-fee CPFP child tx) is allowed and increments `attempt_number`.
    /// - Attempting to submit ANY mutated parent tx for the same vault outpoint
    ///   is hard-refused (`OtsMutatedSpendRefused`) and permanently quarantines
    ///   the vault outpoint so no second witness is ever leaked.
    pub fn submit_pqsb_spend_package(
        &mut self,
        bare_script_pubkey: &[u8],
        raw_parent_spend: &[u8],
        raw_cpfp_child: Option<&[u8]>,
    ) -> Result<MinerSubmissionReceipt, RelayError> {
        if self.relay.exposes_to_public_mempool() {
            return Err(RelayError::PublicMempoolForbidden);
        }
        let verified = verify_bare_pqsb_legacy_cosig_for_network(
            self.network,
            raw_parent_spend,
            0,
            bare_script_pubkey,
        )
        .map_err(RelayError::LocalVerificationFailed)?;
        if verified.tx_version != PQSB_CUSTODY_TX_VERSION {
            return Err(RelayError::PqsbRequiresVersion2 {
                got: verified.tx_version,
            });
        }
        if (verified.vin_sequence & SEQ_BIP68_DISABLE) == 0 {
            return Err(RelayError::SequenceRelativeLockRisk {
                sequence: verified.vin_sequence,
            });
        }

        let parent_meta = parse_tx_summary(raw_parent_spend)?;
        let parent_sha = sha256(raw_parent_spend);
        let key = (verified.vault_id.digest(), parent_meta.vin0_outpoint);

        if let Some(child_bytes) = raw_cpfp_child {
            let child_meta = parse_tx_summary(child_bytes)
                .map_err(|_| RelayError::InvalidCpfpChild("CPFP child tx failed to parse"))?;
            let spends_parent = child_meta.input_outpoints.iter().any(|op| {
                op.txid_raw == parent_meta.txid_raw
                    && (op.vout as usize) < parent_meta.output_scripts.len()
            });
            if !spends_parent {
                return Err(RelayError::InvalidCpfpChild(
                    "CPFP child does not spend any output of the PQSB parent tx",
                ));
            }
        }

        // OTS retry-safety journal check
        let attempt_number = match self.journal.get(&key).cloned() {
            None => 1,
            Some(SubmissionJournalEntry::Active {
                spend_txid_display,
                raw_parent_sha256,
                attempts,
            }) => {
                if spend_txid_display == parent_meta.txid_display && raw_parent_sha256 == parent_sha
                {
                    attempts.saturating_add(1)
                } else {
                    self.journal.insert(
                        key,
                        SubmissionJournalEntry::Quarantined {
                            original_txid_display: spend_txid_display,
                            conflicting_txid_display: parent_meta.txid_display,
                        },
                    );
                    return Err(RelayError::OtsMutatedSpendRefused {
                        original_txid_display: spend_txid_display,
                        attempted_txid_display: parent_meta.txid_display,
                    });
                }
            }
            Some(SubmissionJournalEntry::Quarantined { .. }) => {
                return Err(RelayError::VaultQuarantined);
            }
        };

        // Commit journal BEFORE network I/O so partial transport failures never allow RBF.
        self.journal.insert(
            key,
            SubmissionJournalEntry::Active {
                spend_txid_display: parent_meta.txid_display,
                raw_parent_sha256: parent_sha,
                attempts: attempt_number,
            },
        );

        let mut pkg = vec![raw_parent_spend.to_vec()];
        if let Some(child_bytes) = raw_cpfp_child {
            pkg.push(child_bytes.to_vec());
        }
        let mut receipt = self.relay.submit_package(&pkg)?;
        receipt.attempt_number = attempt_number;
        Ok(receipt)
    }

    /// Submits a compact TRUC `nVersion = 3` 2-of-2 P2WSH `C_i -> C_{i+1}` channel
    /// rollover (optionally with a TRUC `nVersion = 3` CPFP child spending the tail
    /// BIP-433 P2A `0x51024e73` output) through this private-miner relay.
    pub fn submit_truc_rollover_package(
        &self,
        raw_rollover_tx: &[u8],
        raw_p2a_cpfp_child: Option<&[u8]>,
    ) -> Result<MinerSubmissionReceipt, RelayError> {
        validate_truc_rollover_package(raw_rollover_tx, raw_p2a_cpfp_child)?;
        let mut pkg = vec![raw_rollover_tx.to_vec()];
        if let Some(child_bytes) = raw_p2a_cpfp_child {
            pkg.push(child_bytes.to_vec());
        }
        self.relay.submit_package(&pkg)
    }
}

/// Validates TRUC `nVersion = 3` rollover + optional P2A (`0x51024e73`) CPFP child.
pub fn validate_truc_rollover_package(
    raw_rollover_tx: &[u8],
    raw_p2a_cpfp_child: Option<&[u8]>,
) -> Result<(), RelayError> {
    let parent = parse_tx_summary(raw_rollover_tx)?;
    if parent.version != ROLLOVER_TRUC_TX_VERSION {
        return Err(RelayError::RolloverRequiresTrucV3 {
            got: parent.version,
        });
    }
    if let Some(child_bytes) = raw_p2a_cpfp_child {
        let child = parse_tx_summary(child_bytes)
            .map_err(|_| RelayError::InvalidCpfpChild("TRUC P2A child failed to parse"))?;
        if child.version != ROLLOVER_TRUC_TX_VERSION {
            return Err(RelayError::InvalidCpfpChild(
                "TRUC v3 parent requires TRUC v3 CPFP child",
            ));
        }
        let p2a_vout = parent
            .output_scripts
            .iter()
            .position(|spk| is_p2a_script(spk))
            .ok_or(RelayError::InvalidCpfpChild(
                "rollover parent has no BIP-433 P2A (0x51024e73) output",
            ))? as u32;
        let spends_p2a = child
            .input_outpoints
            .iter()
            .any(|op| op.txid_raw == parent.txid_raw && op.vout == p2a_vout);
        if !spends_p2a {
            return Err(RelayError::InvalidCpfpChild(
                "TRUC CPFP child does not spend parent P2A anchor outpoint",
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal Raw Tx Summary & HTTP/1.1 Transport Helpers
// ---------------------------------------------------------------------------

struct TxSummary {
    version: i32,
    txid_raw: [u8; 32],
    txid_display: [u8; 32],
    vin0_outpoint: ParentOutpoint,
    input_outpoints: Vec<ParentOutpoint>,
    output_scripts: Vec<Vec<u8>>,
}

fn parse_tx_summary(raw: &[u8]) -> Result<TxSummary, RelayError> {
    let obs =
        inspect_transaction(raw).map_err(|e| RelayError::LocalVerificationFailed(e.into()))?;
    let version = i32::from_le_bytes(
        raw.get(..4)
            .ok_or(RelayError::InvalidConfig("truncated tx"))?
            .try_into()
            .expect("4 bytes"),
    );
    let mut at = if obs.has_witness { 6usize } else { 4usize };
    let in_count = read_varint(raw, &mut at)?;
    let mut input_outpoints = Vec::with_capacity(in_count);
    for _ in 0..in_count {
        let txid_raw: [u8; 32] = raw
            .get(at..at + 32)
            .ok_or(RelayError::InvalidConfig("truncated vin txid"))?
            .try_into()
            .expect("32 bytes");
        at += 32;
        let vout = u32::from_le_bytes(
            raw.get(at..at + 4)
                .ok_or(RelayError::InvalidConfig("truncated vin vout"))?
                .try_into()
                .expect("4 bytes"),
        );
        at += 4;
        let slen = read_varint(raw, &mut at)?;
        at = at
            .checked_add(slen)
            .and_then(|v| v.checked_add(4))
            .ok_or(RelayError::InvalidConfig("vin overflow"))?;
        input_outpoints.push(ParentOutpoint { txid_raw, vout });
    }
    let out_count = read_varint(raw, &mut at)?;
    let mut output_scripts = Vec::with_capacity(out_count);
    for _ in 0..out_count {
        at = at
            .checked_add(8)
            .ok_or(RelayError::InvalidConfig("vout value overflow"))?;
        let slen = read_varint(raw, &mut at)?;
        let spk = raw
            .get(at..at.saturating_add(slen))
            .ok_or(RelayError::InvalidConfig("truncated vout script"))?;
        at += slen;
        output_scripts.push(spk.to_vec());
    }
    let vin0_outpoint = *input_outpoints
        .first()
        .ok_or(RelayError::InvalidConfig("tx has no inputs"))?;
    let mut txid_display = obs.txid;
    txid_display.reverse();
    Ok(TxSummary {
        version,
        txid_raw: obs.txid,
        txid_display,
        vin0_outpoint,
        input_outpoints,
        output_scripts,
    })
}

fn read_varint(raw: &[u8], at: &mut usize) -> Result<usize, RelayError> {
    let b = *raw
        .get(*at)
        .ok_or(RelayError::InvalidConfig("truncated varint"))?;
    *at += 1;
    let val = match b {
        0..=0xfc => u64::from(b),
        0xfd => {
            let s = raw
                .get(*at..*at + 2)
                .ok_or(RelayError::InvalidConfig("truncated varint16"))?;
            *at += 2;
            u64::from(u16::from_le_bytes(s.try_into().expect("2 bytes")))
        }
        0xfe => {
            let s = raw
                .get(*at..*at + 4)
                .ok_or(RelayError::InvalidConfig("truncated varint32"))?;
            *at += 4;
            u64::from(u32::from_le_bytes(s.try_into().expect("4 bytes")))
        }
        0xff => {
            let s = raw
                .get(*at..*at + 8)
                .ok_or(RelayError::InvalidConfig("truncated varint64"))?;
            *at += 8;
            u64::from_le_bytes(s.try_into().expect("8 bytes"))
        }
    };
    usize::try_from(val).map_err(|_| RelayError::InvalidConfig("varint overflow"))
}

fn txid_display_hex(raw: &[u8]) -> Option<String> {
    let obs = inspect_transaction(raw).ok()?;
    let mut d = obs.txid;
    d.reverse();
    Some(hex_lower(&d))
}

fn http_post_json(
    addr: SocketAddr,
    host: &str,
    path: &str,
    auth: Option<&RelayAuth>,
    body: &str,
    timeout: Duration,
) -> Result<(u16, String), RelayError> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| RelayError::Transport(e.to_string()))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| RelayError::Transport(e.to_string()))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| RelayError::Transport(e.to_string()))?;

    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(a) = auth {
        req.push_str("Authorization: ");
        req.push_str(a.as_header());
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| RelayError::Transport(e.to_string()))?;
    stream
        .write_all(body.as_bytes())
        .map_err(|e| RelayError::Transport(e.to_string()))?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = stream
            .read(&mut buf)
            .map_err(|e| RelayError::Transport(e.to_string()))?;
        if n == 0 {
            break;
        }
        if raw.len() + n > MAX_RELAY_RESPONSE_BYTES {
            return Err(RelayError::Transport("response exceeds 64 KiB cap".into()));
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| RelayError::Transport("malformed HTTP response".into()))?;
    let head = core::str::from_utf8(&raw[..sep])
        .map_err(|_| RelayError::Transport("non-UTF8 HTTP headers".into()))?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| RelayError::Transport("missing HTTP status".into()))?;
    let resp_body = String::from_utf8_lossy(&raw[sep + 4..]).into_owned();
    Ok((status, resp_body))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}
