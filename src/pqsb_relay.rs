//! Direct-to-Miner Submission Interface & Retry-Safe Mempool-Leak Guard
//! for Bare PQSB-Legacy Transactions and P2A CPFP Packages.
//!
//! Because both bare PQSB-Legacy funding (`~10,000 B` bare scriptPubKey) and
//! spending (`~1,750–1,805 B`, `OP_CODESEPARATOR` + `FindAndDelete`) transactions
//! are non-standard under Bitcoin Core default relay policy, this module routes
//! them strictly to cooperating miners (MARA Slipstream HTTP API, private mining
//! pool RPC, or direct block-template submission) and NEVER broadcasts to the
//! public P2P mempool.
//!
//! Retry safety guarantees:
//! - Every PQSB-Legacy parent spend is locally verified before submission.
//! - Retrying a dropped/stalled submission MUST send the exact bit-identical
//!   parent transaction bytes (`sha256` equality), while permitting an updated
//!   higher-fee CPFP child spending the P2A anchor.
//! - Any attempt to submit a mutated or conflicting spend for the same vault
//!   outpoint is hard-refused and permanently quarantines the vault locally.
//!
//! Zero external crates (`std::net` HTTP/1.1 only), `#![forbid(unsafe_code)]`.

use crate::hash256::sha256;
use crate::pqsb_legacy::{
    hex_encode, verify_pqsb_legacy_input, PqsbLegacyError, PqsbNetwork, PqsbVaultId, RawTx,
    P2A_SCRIPT_PUBKEY,
};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub const MAX_RELAY_RESPONSE_BYTES: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayEndpointPolicy {
    LoopbackOnly,
    /// Required for non-loopback endpoints (use over TLS reverse proxy or private VPN).
    ExplicitRemoteOptIn,
}

#[derive(Clone)]
pub struct RelayBearerAuth {
    header_value: String,
}

impl RelayBearerAuth {
    pub fn bearer(token: &str) -> Result<Self, RelayError> {
        if token.is_empty() || token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(RelayError::InvalidConfig("malformed bearer token"));
        }
        Ok(Self {
            header_value: format!("Bearer {token}"),
        })
    }

    pub fn basic_encoded(base64_user_pass: &str) -> Result<Self, RelayError> {
        if base64_user_pass.is_empty()
            || base64_user_pass.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(RelayError::InvalidConfig("malformed basic auth"));
        }
        Ok(Self {
            header_value: format!("Basic {base64_user_pass}"),
        })
    }

    fn as_header(&self) -> &str {
        &self.header_value
    }
}

impl core::fmt::Debug for RelayBearerAuth {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("RelayBearerAuth(<redacted>)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayError {
    InvalidConfig(&'static str),
    NonLoopbackRefused,
    PublicMempoolForbidden,
    LocalConsensusVerificationFailed(PqsbLegacyError),
    SequenceRelativeLockRisk,
    InvalidCpfpChild(&'static str),
    OtsMutatedSpendRefused {
        original_txid_raw: [u8; 32],
        attempted_txid_raw: [u8; 32],
    },
    VaultQuarantined,
    Transport(String),
    HttpStatus { status: u16, body: String },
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
/// or regtest block-template miner). Public-mempool relays MUST NOT implement this.
pub trait DirectMinerRelay {
    fn backend_name(&self) -> &str;
    /// Must return `false`; `SafeDirectMinerSubmitter` refuses any backend returning `true`.
    fn exposes_to_public_mempool(&self) -> bool {
        false
    }
    fn submit_nonstandard_package(
        &self,
        raw_txs: &[Vec<u8>],
    ) -> Result<MinerSubmissionReceipt, RelayError>;
}

// ---------------------------------------------------------------------------
// MARA Slipstream Direct-to-Miner HTTP Client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MaraSlipstreamClient {
    addr: SocketAddr,
    host_header: String,
    path: String,
    auth: Option<RelayBearerAuth>,
    timeout: Duration,
}

impl MaraSlipstreamClient {
    pub fn new(
        addr: SocketAddr,
        host_header: String,
        path: String,
        auth: Option<RelayBearerAuth>,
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

    fn submit_nonstandard_package(
        &self,
        raw_txs: &[Vec<u8>],
    ) -> Result<MinerSubmissionReceipt, RelayError> {
        if raw_txs.is_empty() {
            return Err(RelayError::InvalidConfig("empty package"));
        }
        let hex_items: Vec<String> = raw_txs.iter().map(|t| format!("\"{}\"", hex_encode(t))).collect();
        let body = if raw_txs.len() == 1 {
            format!("{{\"tx_hex\":{},\"private_direct\":true}}", hex_items[0])
        } else {
            format!(
                "{{\"package\":[{}],\"private_direct\":true}}",
                hex_items.join(",")
            )
        };
        let (status, resp_body) =
            http_post_json(self.addr, &self.host_header, &self.path, self.auth.as_ref(), &body, self.timeout)?;
        if !(200..300).contains(&status) {
            return Err(RelayError::HttpStatus {
                status,
                body: resp_body,
            });
        }
        let parent_txid_hex = RawTx::parse(&raw_txs[0])
            .map(|t| t.txid_display_hex())
            .unwrap_or_default();
        let cpfp_child_txid_hex = raw_txs
            .get(1)
            .and_then(|raw| RawTx::parse(raw).ok())
            .map(|t| t.txid_display_hex());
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
// Private Pool / Direct Block-Template JSON-RPC Client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivatePoolRpcMethod {
    /// Private mining pool / custom Bitcoin Core `generateblock(miner_addr, [tx_hex...])`
    GenerateBlock,
    /// Private pool non-standard package RPC `submitnonstandardpackage([tx_hex...])`
    SubmitNonstandardPackage,
}

#[derive(Debug, Clone)]
pub struct PrivatePoolRpcClient {
    addr: SocketAddr,
    auth: RelayBearerAuth,
    method: PrivatePoolRpcMethod,
    miner_address: Option<String>,
    timeout: Duration,
}

impl PrivatePoolRpcClient {
    pub fn new(
        addr: SocketAddr,
        auth: RelayBearerAuth,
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
            timeout: Duration::from_secs(30),
        })
    }
}

impl DirectMinerRelay for PrivatePoolRpcClient {
    fn backend_name(&self) -> &str {
        match self.method {
            PrivatePoolRpcMethod::GenerateBlock => "private-pool-generateblock",
            PrivatePoolRpcMethod::SubmitNonstandardPackage => "private-pool-nonstandard-pkg",
        }
    }

    fn exposes_to_public_mempool(&self) -> bool {
        false
    }

    fn submit_nonstandard_package(
        &self,
        raw_txs: &[Vec<u8>],
    ) -> Result<MinerSubmissionReceipt, RelayError> {
        if raw_txs.is_empty() {
            return Err(RelayError::InvalidConfig("empty package"));
        }
        let hex_arr: Vec<String> = raw_txs
            .iter()
            .map(|t| format!("\"{}\"", hex_encode(t)))
            .collect();
        let body = match self.method {
            PrivatePoolRpcMethod::GenerateBlock => {
                let addr = self.miner_address.as_deref().unwrap_or_default();
                format!(
                    "{{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"generateblock\",\"params\":[\"{addr}\",[{}]]}}",
                    hex_arr.join(",")
                )
            }
            PrivatePoolRpcMethod::SubmitNonstandardPackage => {
                format!(
                    "{{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"submitnonstandardpackage\",\"params\":[[{}]]}}",
                    hex_arr.join(",")
                )
            }
        };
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
        let parent_txid_hex = RawTx::parse(&raw_txs[0])
            .map(|t| t.txid_display_hex())
            .unwrap_or_default();
        let cpfp_child_txid_hex = raw_txs
            .get(1)
            .and_then(|raw| RawTx::parse(raw).ok())
            .map(|t| t.txid_display_hex());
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
        spend_txid_raw: [u8; 32],
        raw_parent_sha256: [u8; 32],
        attempts: u32,
    },
    Quarantined {
        original_txid_raw: [u8; 32],
        conflicting_txid_raw: [u8; 32],
    },
}

/// Wraps any `DirectMinerRelay` with strict OTS retry safety, pre-flight bare
/// PQSB-Legacy verification, P2A CPFP validation, and public-mempool denial.
pub struct SafeDirectMinerSubmitter<R: DirectMinerRelay> {
    network: PqsbNetwork,
    relay: R,
    journal: BTreeMap<(PqsbVaultId, [u8; 32], u32), SubmissionJournalEntry>,
}

impl<R: DirectMinerRelay> SafeDirectMinerSubmitter<R> {
    pub fn new(network: PqsbNetwork, relay: R) -> Result<Self, RelayError> {
        if relay.exposes_to_public_mempool() {
            return Err(RelayError::PublicMempoolForbidden);
        }
        Ok(Self {
            network,
            relay,
            journal: BTreeMap::new(),
        })
    }

    pub fn journal_entry(
        &self,
        vault_id: PqsbVaultId,
        funding_txid_raw: [u8; 32],
        funding_vout: u32,
    ) -> Option<&SubmissionJournalEntry> {
        self.journal.get(&(vault_id, funding_txid_raw, funding_vout))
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
        let _ = RawTx::parse(raw_funding_tx).map_err(RelayError::LocalConsensusVerificationFailed)?;
        self.relay
            .submit_nonstandard_package(&[raw_funding_tx.to_vec()])
    }

    /// Verifies and submits a bare PQSB-Legacy spend transaction (optionally
    /// accompanied by a P2A CPFP fee-bump child tx) directly to a private miner.
    ///
    /// Retry safety:
    /// - Re-submitting the EXACT bit-identical parent tx (even with a newer,
    ///   higher-fee P2A CPFP child tx!) is allowed and increments `attempt_number`.
    /// - Attempting to submit ANY mutated parent tx for the same vault outpoint
    ///   is hard-refused (`OtsMutatedSpendRefused`) and permanently quarantines
    ///   the vault outpoint so no second witness is ever leaked.
    pub fn submit_spend_package(
        &mut self,
        bare_script_pubkey: &[u8],
        raw_parent_spend: &[u8],
        raw_cpfp_child: Option<&[u8]>,
    ) -> Result<MinerSubmissionReceipt, RelayError> {
        if self.relay.exposes_to_public_mempool() {
            return Err(RelayError::PublicMempoolForbidden);
        }
        let verified = verify_pqsb_legacy_input(self.network, raw_parent_spend, 0, bare_script_pubkey)
            .map_err(RelayError::LocalConsensusVerificationFailed)?;
        if !verified.sequence_bip68_disabled {
            return Err(RelayError::SequenceRelativeLockRisk);
        }

        let parent_tx = RawTx::parse(raw_parent_spend)
            .map_err(RelayError::LocalConsensusVerificationFailed)?;
        let parent_txid = parent_tx.txid_raw();
        let parent_sha = sha256(raw_parent_spend);
        let key = (
            verified.vault_id,
            parent_tx.inputs[0].prev_txid_raw,
            parent_tx.inputs[0].prev_vout,
        );

        // Validate optional CPFP child spends parent's P2A output without mutating parent
        if let Some(child_bytes) = raw_cpfp_child {
            let child = RawTx::parse(child_bytes)
                .map_err(|_| RelayError::InvalidCpfpChild("child tx failed to parse"))?;
            let p2a_vout = parent_tx
                .outputs
                .iter()
                .position(|o| o.script_pubkey.as_slice() == P2A_SCRIPT_PUBKEY)
                .ok_or(RelayError::InvalidCpfpChild(
                    "parent spend has no P2A anchor output",
                ))? as u32;
            let spends_p2a = child
                .inputs
                .iter()
                .any(|inp| inp.prev_txid_raw == parent_txid && inp.prev_vout == p2a_vout);
            if !spends_p2a {
                return Err(RelayError::InvalidCpfpChild(
                    "CPFP child does not spend parent P2A anchor outpoint",
                ));
            }
        }

        // OTS retry-safety journal check
        let attempt_number = match self.journal.get(&key).cloned() {
            None => 1,
            Some(SubmissionJournalEntry::Active {
                spend_txid_raw,
                raw_parent_sha256,
                attempts,
            }) => {
                if spend_txid_raw == parent_txid && raw_parent_sha256 == parent_sha {
                    attempts.saturating_add(1)
                } else {
                    self.journal.insert(
                        key,
                        SubmissionJournalEntry::Quarantined {
                            original_txid_raw: spend_txid_raw,
                            conflicting_txid_raw: parent_txid,
                        },
                    );
                    return Err(RelayError::OtsMutatedSpendRefused {
                        original_txid_raw: spend_txid_raw,
                        attempted_txid_raw: parent_txid,
                    });
                }
            }
            Some(SubmissionJournalEntry::Quarantined { .. }) => {
                return Err(RelayError::VaultQuarantined);
            }
        };

        // Record immutable commitment BEFORE network I/O so partial failures never permit mutation
        self.journal.insert(
            key,
            SubmissionJournalEntry::Active {
                spend_txid_raw: parent_txid,
                raw_parent_sha256: parent_sha,
                attempts: attempt_number,
            },
        );

        let mut pkg = vec![raw_parent_spend.to_vec()];
        if let Some(child_bytes) = raw_cpfp_child {
            pkg.push(child_bytes.to_vec());
        }
        let mut receipt = self.relay.submit_nonstandard_package(&pkg)?;
        receipt.attempt_number = attempt_number;
        Ok(receipt)
    }
}

fn http_post_json(
    addr: SocketAddr,
    host: &str,
    path: &str,
    auth: Option<&RelayBearerAuth>,
    body: &str,
    timeout: Duration,
) -> Result<(u16, String), RelayError> {
    let mut stream =
        TcpStream::connect_timeout(&addr, timeout).map_err(|e| RelayError::Transport(e.to_string()))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pqsb_legacy::{
        script_push, PqsbLegacyLock, PqsbLegacyParams, TxIn, TxOut, DEFAULT_PAST_LOCKTIME,
        P2A_MIN_VALUE_SATS, SEQ_BIP68_DISABLE,
    };
    use std::cell::RefCell;

    struct MockMinerRelay {
        leaks: bool,
        submitted: RefCell<Vec<Vec<Vec<u8>>>>,
    }
    impl DirectMinerRelay for MockMinerRelay {
        fn backend_name(&self) -> &str {
            "mock-direct-miner"
        }
        fn exposes_to_public_mempool(&self) -> bool {
            self.leaks
        }
        fn submit_nonstandard_package(
            &self,
            raw_txs: &[Vec<u8>],
        ) -> Result<MinerSubmissionReceipt, RelayError> {
            self.submitted.borrow_mut().push(raw_txs.to_vec());
            let parent_txid_hex = RawTx::parse(&raw_txs[0]).unwrap().txid_display_hex();
            let cpfp_child_txid_hex = raw_txs
                .get(1)
                .map(|b| RawTx::parse(b).unwrap().txid_display_hex());
            Ok(MinerSubmissionReceipt {
                backend: self.backend_name().to_owned(),
                parent_txid_hex,
                cpfp_child_txid_hex,
                accepted: true,
                miner_reference: "mock-block-0".into(),
                attempt_number: 1,
            })
        }
    }

    #[test]
    fn refuses_public_mempool_backend() {
        let bad = MockMinerRelay {
            leaks: true,
            submitted: RefCell::new(Vec::new()),
        };
        assert!(matches!(
            SafeDirectMinerSubmitter::new(PqsbNetwork::Regtest, bad),
            Err(RelayError::PublicMempoolForbidden)
        ));
    }

    #[test]
    fn allows_idempotent_retry_with_bumped_cpfp_child_and_blocks_rbf_parent() {
        let seed = [0x66u8; 32];
        let lock = PqsbLegacyLock::derive_from_hd_seed(
            &seed,
            9,
            PqsbLegacyParams::LEVEL_REGTEST_FAST,
        )
        .unwrap();
        let fund_txid = [0xaa; 32];
        let mut op_ret = vec![0x6a];
        op_ret.extend_from_slice(&script_push(b"tl210,1,50000,0,ref:0").unwrap());
        let outs1 = vec![
            TxOut {
                value_sats: 90_000,
                script_pubkey: [vec![0x00, 20], vec![0x11; 20]].concat(),
            },
            TxOut {
                value_sats: 0,
                script_pubkey: op_ret.clone(),
            },
            TxOut {
                value_sats: P2A_MIN_VALUE_SATS,
                script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
            },
        ];
        let (spend1, _) = lock
            .solve_cpu(fund_txid, 0, outs1, DEFAULT_PAST_LOCKTIME, 1_000_000)
            .unwrap();
        let raw1 = spend1.serialize(false);
        let txid1 = spend1.txid_raw();

        let make_child = |change_sats: u64| {
            RawTx {
                version: 2,
                inputs: vec![TxIn {
                    prev_txid_raw: txid1,
                    prev_vout: 2,
                    script_sig: vec![],
                    sequence: SEQ_BIP68_DISABLE,
                    witness: vec![],
                }],
                outputs: vec![TxOut {
                    value_sats: change_sats,
                    script_pubkey: [vec![0x00, 20], vec![0x22; 20]].concat(),
                }],
                locktime: 0,
            }
            .serialize(false)
        };

        let relay = MockMinerRelay {
            leaks: false,
            submitted: RefCell::new(Vec::new()),
        };
        let mut submitter = SafeDirectMinerSubmitter::new(PqsbNetwork::Regtest, relay).unwrap();

        // Attempt 1 with initial CPFP child
        let r1 = submitter
            .submit_spend_package(&lock.script_pubkey, &raw1, Some(&make_child(100_000)))
            .unwrap();
        assert_eq!(r1.attempt_number, 1);

        // Attempt 2: bit-identical parent + higher-fee CPFP child -> PERMITTED!
        let r2 = submitter
            .submit_spend_package(&lock.script_pubkey, &raw1, Some(&make_child(80_000)))
            .unwrap();
        assert_eq!(r2.attempt_number, 2);

        // Attempt 3: mutated RBF parent spend -> HARD-REFUSED & QUARANTINED!
        let outs2 = vec![
            TxOut {
                value_sats: 88_000,
                script_pubkey: [vec![0x00, 20], vec![0x11; 20]].concat(),
            },
            TxOut {
                value_sats: 0,
                script_pubkey: op_ret,
            },
            TxOut {
                value_sats: P2A_MIN_VALUE_SATS,
                script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
            },
        ];
        let (spend2, _) = lock
            .solve_cpu(fund_txid, 0, outs2, DEFAULT_PAST_LOCKTIME + 1, 1_000_000)
            .unwrap();
        let raw2 = spend2.serialize(false);
        assert!(matches!(
            submitter.submit_spend_package(&lock.script_pubkey, &raw2, None),
            Err(RelayError::OtsMutatedSpendRefused { .. })
        ));
        assert!(matches!(
            submitter.journal_entry(lock.vault_id(PqsbNetwork::Regtest), fund_txid, 0),
            Some(SubmissionJournalEntry::Quarantined { .. })
        ));
    }
}
