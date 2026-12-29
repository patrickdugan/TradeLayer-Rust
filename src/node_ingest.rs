//! Admission-to-economy ingest: authenticated TradeLayer candidates from one
//! observed raw Bitcoin block become one `UnverifiedSourceBlock`, which the
//! durable economic chain applies; an observer fork rolls the chain back.
//!
//! `docs/NODE.md` states the scope. In short: a candidate reaches the source
//! runner only when `admission::admit_block` authenticated its sender (input
//! 0, P2PKH or P2WPKH, SIGHASH_ALL) and proved the transaction included in the
//! block. Refused candidates are omitted: the runner records the candidates it
//! is given, and a candidate without a proven sender has no sender to give.
//!
//! # Height invariant
//!
//! Heights are absolute. The economic chain is anchored at the node's base
//! tip (`NodeBinding::base`, the node's `--anchor-*`), which must be the
//! chain's own `EconomicChainConfig::anchor()`; any other anchor is
//! `IngestError::Misaligned` and nothing is applied. The first block applied
//! is `base.height + 1`, and every block carries its observed height, so the
//! source rules see the heights of the observed chain. Before every apply the
//! economic tip must be the observer's anchor or a block on the observer's
//! selected chain, and the block applied must be that tip's child on that
//! chain. Any other state is `IngestError::Misaligned` and nothing is applied.

use crate::admission::{
    admit_block_with_zk_frames, AdmissionContext, AdmissionError, AdmissionNetwork,
    CandidateOutcome, ParentOutpoint, ParentOutput, ParentOutputSource, ParentSourceError,
};
use crate::bitcoin_inclusion::BitcoinPowProfile;
use crate::bitcoin_witness_binding::{
    inspect_bitcoin_witness_binding, BitcoinWitnessRules, ExpectedWitnessBlock,
};
use crate::chain::{BlockHeader, BlockId, Tip};
use crate::consensus_source::{
    SourceBlockMode, SourceBlockReport, SourceTransaction, UnverifiedSourceBlock,
};
use crate::daemon::{DaemonError, RawObservation};
use crate::economic_chain::{
    DurableEconomicChain, DurableEconomicError, EconomicChain, EconomicHead,
};
use crate::ledger::TxId;
use crate::network_profile::TradeLayerMainnet;
use crate::read_only::{hex_bytes, CarrierFormat};
use crate::validity_source::SourceValue;
use crate::zk_verify::{zk_row_payload, ZkNodeFrame, ZkVerifier, MAX_ZK_NODE_FRAME_BYTES};

/// The sender scope the node admits, reported by every status surface.
pub const ADMISSION_SCOPE: &str = "input0-p2pkh-p2wpkh-sighash-all";
/// Refusals listed individually in one block report; the rest are only counted.
pub const MAX_LISTED_REFUSALS: usize = 32;
const COIN: f64 = 100_000_000.0;

#[derive(Debug)]
pub enum IngestError {
    /// The economic tip, the observer's chain and the next block do not line up.
    Misaligned(&'static str),
    /// The block cannot be trusted as bytes: header, proof of work, parent,
    /// witness commitment or transaction boundaries.
    Admission(AdmissionError),
    /// The parent-output source failed; refusing the candidates instead would
    /// make the state depend on the outage.
    PrevoutsUnavailable(String),
    Economic(DurableEconomicError),
    Observer(DaemonError),
    /// The observer's fork evidence names no common ancestor to roll back to.
    ForkUnresolved(&'static str),
}
impl core::fmt::Display for IngestError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Misaligned(why) => write!(f, "Misaligned({why})"),
            Self::Admission(e) => write!(f, "Admission({e})"),
            Self::PrevoutsUnavailable(why) => write!(f, "PrevoutsUnavailable({why})"),
            Self::Economic(e) => write!(f, "Economic({e})"),
            Self::Observer(e) => write!(f, "Observer({e})"),
            Self::ForkUnresolved(why) => write!(f, "ForkUnresolved({why})"),
        }
    }
}
impl std::error::Error for IngestError {}
impl From<DurableEconomicError> for IngestError {
    fn from(value: DurableEconomicError) -> Self {
        Self::Economic(value)
    }
}
impl From<DaemonError> for IngestError {
    fn from(value: DaemonError) -> Self {
        Self::Observer(value)
    }
}

type Result<T> = core::result::Result<T, IngestError>;

/// The observed base the economic chain is anchored at; see the module
/// documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeBinding {
    pub network: TradeLayerMainnet,
    /// The observed tip the economic chain is anchored at. The chain's
    /// configured anchor must equal it.
    pub base: Tip,
}
impl NodeBinding {
    /// Refuses a chain anchored anywhere but at the base tip.
    pub fn require_anchor(&self, chain: &EconomicChain) -> Result<()> {
        if chain.config().anchor() != self.base {
            return Err(IngestError::Misaligned(
                "the economic anchor is not the node's base tip",
            ));
        }
        Ok(())
    }
    /// The economic header of an observed block: the same height, id and
    /// parent. The block must lie above the base, and the first block above it
    /// must extend it.
    pub fn economic_header(&self, observed: BlockHeader) -> Result<BlockHeader> {
        if observed.height <= self.base.height {
            return Err(IngestError::Misaligned("block is not above the base tip"));
        }
        if observed.height == self.base.height.saturating_add(1) && observed.parent != self.base.id
        {
            return Err(IngestError::Misaligned(
                "first block does not extend the base",
            ));
        }
        Ok(observed)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NodeIngestConfig {
    pub binding: NodeBinding,
    pub admission_network: AdmissionNetwork,
    pub pow: BitcoinPowProfile,
    pub rules: BitcoinWitnessRules,
    pub mode: SourceBlockMode,
}

/// Supplies the parent outputs of one block, fetched once and only when a
/// candidate needs them. The answers are claims; admission verifies them.
pub trait PrevoutProvider {
    fn parent_source(
        &mut self,
        block: BlockId,
    ) -> core::result::Result<Box<dyn ParentOutputSource>, String>;
}

struct LazyParents<'a, P: PrevoutProvider + ?Sized> {
    provider: &'a mut P,
    block: BlockId,
    source: Option<Box<dyn ParentOutputSource>>,
    failure: Option<String>,
}
impl<P: PrevoutProvider + ?Sized> ParentOutputSource for LazyParents<'_, P> {
    fn parent_output(
        &mut self,
        outpoint: &ParentOutpoint,
    ) -> core::result::Result<Option<ParentOutput>, ParentSourceError> {
        if self.failure.is_some() {
            return Err(ParentSourceError::Unavailable);
        }
        if self.source.is_none() {
            match self.provider.parent_source(self.block) {
                Ok(source) => self.source = Some(source),
                Err(why) => {
                    self.failure = Some(why);
                    return Err(ParentSourceError::Unavailable);
                }
            }
        }
        self.source
            .as_mut()
            .expect("source loaded above")
            .parent_output(outpoint)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedCandidate {
    /// Display-order txid, hex.
    pub txid: String,
    pub position: u32,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct BlockReport {
    pub observed: Tip,
    pub economic_height: u64,
    /// Candidates the admission pass examined.
    pub candidates: usize,
    pub authenticated: usize,
    /// Refused candidates, the first `MAX_LISTED_REFUSALS` of them.
    pub refused: Vec<RefusedCandidate>,
    pub refused_total: usize,
    /// Authenticated candidates the source runner has no input form for: the
    /// binary `TLR` carrier format and non-ASCII legacy payloads.
    pub unrepresentable: usize,
    pub submitted: usize,
    /// Of the submitted rows, those that are `ZkVerifyV1` frames (always 0 with the policy off).
    pub zk_items: usize,
    pub source: SourceBlockReport,
}

/// One admitted block, before it is applied.
#[derive(Debug, Clone)]
pub struct AdmittedBlock {
    pub block: UnverifiedSourceBlock,
    pub report: BlockReport,
}

fn number(value: f64) -> SourceValue {
    SourceValue::number(value)
}

/// `(satoshis, script)` of each output, or `None` when the bytes do not parse.
fn transaction_outputs(raw: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    fn varint(raw: &[u8], at: &mut usize) -> Option<u64> {
        let first = *raw.get(*at)?;
        *at += 1;
        let width = match first {
            0..=0xfc => return Some(u64::from(first)),
            0xfd => 2,
            0xfe => 4,
            _ => 8,
        };
        let bytes = raw.get(*at..at.checked_add(width)?)?;
        *at += width;
        Some(
            bytes
                .iter()
                .rev()
                .fold(0u64, |value, byte| (value << 8) | u64::from(*byte)),
        )
    }
    let mut at = 4usize;
    if raw.get(4) == Some(&0) && raw.get(5) == Some(&1) {
        at = 6;
    }
    let inputs = varint(raw, &mut at)?;
    for _ in 0..inputs {
        at = at.checked_add(36)?;
        let script = usize::try_from(varint(raw, &mut at)?).ok()?;
        at = at.checked_add(script)?.checked_add(4)?;
    }
    let count = varint(raw, &mut at)?;
    let mut outputs = Vec::new();
    for _ in 0..count {
        let value = u64::from_le_bytes(raw.get(at..at.checked_add(8)?)?.try_into().ok()?);
        at += 8;
        let length = usize::try_from(varint(raw, &mut at)?).ok()?;
        let script = raw.get(at..at.checked_add(length)?)?;
        at += length;
        outputs.push((value, script));
    }
    Some(outputs)
}

fn output_address(network: AdmissionNetwork, script: &[u8]) -> Option<String> {
    match crate::pqsb_vault::classify_raw_script_for_network(network, script) {
        crate::pqsb_vault::RawScriptClass::Participant(participant) => match participant {
            crate::pqsb_vault::ParticipantId::P2sh(_) => None,
            other => Some(other.to_account_string(network)),
        },
        crate::pqsb_vault::RawScriptClass::OpReturn(_)
        | crate::pqsb_vault::RawScriptClass::PayToAnchor
        | crate::pqsb_vault::RawScriptClass::Unsupported => None,
    }
}

/// The source-runner row of one authenticated candidate, or `None` when the
/// runner has no input form for its carrier.
///
/// - `txid`, `position`: the display-order txid and block position.
/// - `payload`: the carrier text after the `tl` marker (type character first).
/// - `marker`: `"tl"`.
/// - `sender`: the authenticated address; `sender_amount`: the claimed parent
///   output value in coin units (signed only for P2WPKH).
/// - `reference`: one `{vout, address, satoshis}` object per P2PKH or P2WPKH
///   output other than the carrier, in output order; `reference_amount`: the
///   first such output's value in coin units, 0 when there is none. These
///   bytes belong to the included transaction.
fn source_transaction(
    network: AdmissionNetwork,
    outcome: &CandidateOutcome,
    outputs: &[(u64, &[u8])],
    zk_frames: bool,
) -> Option<SourceTransaction> {
    let CandidateOutcome::Authenticated {
        txid,
        position,
        sender,
        payload,
        ..
    } = outcome
    else {
        return None;
    };
    if zk_frames
        && payload.format == CarrierFormat::LegacyAscii
        && ZkNodeFrame::is_zk_frame(&payload.payload)
    {
        return zk_transaction(
            *txid,
            *position,
            payload.vout,
            &sender.address,
            &payload.payload,
        );
    }
    if payload.format != CarrierFormat::LegacyAscii || !payload.payload.starts_with(b"tl") {
        return None;
    }
    let text = core::str::from_utf8(&payload.payload[2..]).ok()?;
    if !text.is_ascii() || text.is_empty() {
        return None;
    }
    let mut reference = Vec::new();
    let mut first_amount = None;
    for (vout, (satoshis, script)) in outputs.iter().enumerate() {
        if vout as u32 == payload.vout {
            continue;
        }
        if let Some(address) = output_address(network, script) {
            first_amount.get_or_insert(*satoshis);
            reference.push(SourceValue::Object(vec![
                ("vout".to_owned(), number(vout as f64)),
                ("address".to_owned(), SourceValue::String(address)),
                ("satoshis".to_owned(), number(*satoshis as f64)),
            ]));
        }
    }
    Some(SourceTransaction {
        position: *position,
        txid: TxId::from_bytes(*txid),
        payload: text.to_owned(),
        marker: SourceValue::String("tl".into()),
        sender: SourceValue::String(sender.address.clone()),
        reference: SourceValue::Array(reference),
        sender_amount: number(sender.parent_amount_satoshis as f64 / COIN),
        reference_amount: number(first_amount.unwrap_or(0) as f64 / COIN),
    })
}

/// The source-runner row of an authenticated ZK frame: the position, the display-order
/// txid and the admitted sender, with the frame in hex behind `ZK_ROW_PREFIX`. Slot 0x01
/// vault frames (`0x27`/`0x28`) also record the OP_RETURN carrier `vout` in `reference` so
/// `vault_id = keccak256(txid || vout || sender || property_id)` is bound to the exact output.
fn zk_transaction(
    txid: [u8; 32],
    position: u32,
    vout: u32,
    sender: &str,
    frame: &[u8],
) -> Option<SourceTransaction> {
    if frame.len() > MAX_ZK_NODE_FRAME_BYTES {
        return None;
    }
    let decoded = ZkNodeFrame::decode(frame).ok()?;
    let reference = match decoded {
        ZkNodeFrame::VaultCreate(_)
        | ZkNodeFrame::Settle(_)
        | ZkNodeFrame::ServeEscrowCreate(_)
        | ZkNodeFrame::ServeSettle(_)
        | ZkNodeFrame::BtcPayCreate(_)
        | ZkNodeFrame::BtcPayAccept(_)
        | ZkNodeFrame::BtcPayCoopRelease(_)
        | ZkNodeFrame::BtcPayZkClear(_)
        | ZkNodeFrame::BtcPayCancelOrExpire(_)
        | ZkNodeFrame::RsiChallengeCreate(_)
        | ZkNodeFrame::RsiJobClaim(_)
        | ZkNodeFrame::RsiJobSettle(_)
        | ZkNodeFrame::RsiChallengeClose(_) => {
            SourceValue::Object(vec![("vout".to_owned(), number(vout as f64))])
        }
        ZkNodeFrame::Verify(_) | ZkNodeFrame::Register(_) | ZkNodeFrame::Activate(_) => {
            SourceValue::Array(Vec::new())
        }
    };
    Some(SourceTransaction {
        position,
        txid: TxId::from_bytes(txid),
        payload: zk_row_payload(frame),
        marker: SourceValue::String("tl".into()),
        sender: SourceValue::String(sender.to_owned()),
        reference,
        sender_amount: number(0.0),
        reference_amount: number(0.0),
    })
}

/// Admits one raw Bitcoin block and converts its authenticated candidates into `SourceTransaction`
/// rows (including binary ZK and Slot 0x01 vault frames when `zk_frames` is true).
pub fn admit_raw_block_source_transactions<S: ParentOutputSource + ?Sized>(
    raw_block: &[u8],
    context: &AdmissionContext,
    source: &mut S,
    zk_frames: bool,
) -> core::result::Result<(Vec<SourceTransaction>, Vec<CandidateOutcome>), AdmissionError> {
    let outcomes = admit_block_with_zk_frames(raw_block, context, source, zk_frames)?;
    let mut transactions = Vec::new();
    if outcomes.iter().any(CandidateOutcome::is_authenticated) {
        let relation = inspect_bitcoin_witness_binding(
            raw_block,
            ExpectedWitnessBlock {
                tip: Tip {
                    height: context.height,
                    id: context.block,
                },
                parent: context.parent,
                rules: context.rules,
            },
        )
        .map_err(AdmissionError::Witness)?;
        for outcome in &outcomes {
            if !outcome.is_authenticated() {
                continue;
            }
            let raw = relation
                .raw_transaction(outcome.position() as usize)
                .ok_or(AdmissionError::Transaction(
                    crate::read_only::ScanError::Truncated,
                ))?;
            let outputs = transaction_outputs(raw).ok_or(AdmissionError::Transaction(
                crate::read_only::ScanError::Truncated,
            ))?;
            if let Some(row) = source_transaction(context.network, outcome, &outputs, zk_frames) {
                transactions.push(row);
            }
        }
    }
    Ok((transactions, outcomes))
}

/// Proof verification for the node: the verifier `NodeIngest` hands to the economic chain.
#[derive(Clone, Copy)]
pub struct ZkIngest {
    verifier: &'static (dyn ZkVerifier + Sync),
}
impl ZkIngest {
    pub const fn new(verifier: &'static (dyn ZkVerifier + Sync)) -> Self {
        Self { verifier }
    }
}
impl core::fmt::Debug for ZkIngest {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ZkIngest")
    }
}

/// See `NodeIngest::locate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locate {
    Apply(usize),
    Ahead,
    Fork(Tip),
}

#[derive(Debug, Clone, Copy)]
pub struct NodeIngest {
    config: NodeIngestConfig,
    zk: Option<ZkIngest>,
}
impl NodeIngest {
    pub const fn new(config: NodeIngestConfig) -> Self {
        Self { config, zk: None }
    }
    /// Turns on `ZkVerifyV1` ingest: authenticated type-36 family frames become ZK rows and the
    /// economic chain verifies their proofs with `zk`. The chain's config must enable the policy
    /// (`SourceConsensusConfig::zk_verify`); `apply` refuses a chain that does not.
    pub const fn with_zk(mut self, zk: ZkIngest) -> Self {
        self.zk = Some(zk);
        self
    }
    pub const fn zk_enabled(&self) -> bool {
        self.zk.is_some()
    }
    pub const fn config(&self) -> &NodeIngestConfig {
        &self.config
    }
    pub const fn binding(&self) -> &NodeBinding {
        &self.config.binding
    }

    /// Where the economic chain stands against the observer's view: `anchor`
    /// and the selected chain `canonical` above it.
    ///
    /// - `Apply(i)`: the economic tip is the anchor or `canonical[i - 1]`;
    ///   `canonical[i]`, when it exists, is the next block to apply.
    /// - `Ahead`: the economic tip is above the observer's tip and the
    ///   observer's tip is on the economic chain. A rotated observer
    ///   re-fetches history below the economic tip; nothing is applied until
    ///   it passes the tip.
    /// - `Fork(block)`: the economic tip is not on the observer's chain but
    ///   `block`, the highest block both chains hold, is. The economic chain
    ///   must go back to it.
    ///
    /// Anything else is `Misaligned`: the economic chain shares no block with
    /// the observer's view, or ends below its anchor.
    pub fn locate(
        &self,
        chain: &EconomicChain,
        anchor: Tip,
        canonical: &[BlockHeader],
    ) -> Result<Locate> {
        self.config.binding.require_anchor(chain)?;
        let observed = chain.tip();
        if observed == anchor {
            return Ok(Locate::Apply(0));
        }
        if let Some(index) = canonical
            .iter()
            .position(|h| h.height == observed.height && h.id == observed.id)
        {
            return Ok(Locate::Apply(index + 1));
        }
        if observed.height < anchor.height {
            return Err(IngestError::Misaligned(
                "economic tip is below the observer's anchor",
            ));
        }
        // The economic chain's block ids by observed height.
        let frames = &chain.state().source_consensus_state().frames;
        let binding = &self.config.binding;
        let holds = |tip: Tip| -> bool {
            match tip.height.checked_sub(binding.base.height) {
                Some(0) => tip.id == binding.base.id,
                Some(e) => usize::try_from(e - 1)
                    .ok()
                    .and_then(|index| frames.get(index))
                    .is_some_and(|f| f.header.height == tip.height && f.header.id == tip.id),
                None => false,
            }
        };
        let view = || {
            canonical
                .iter()
                .map(|h| Tip {
                    height: h.height,
                    id: h.id,
                })
                .rev()
                .chain(core::iter::once(anchor))
        };
        let Some(shared) = view().find(|tip| holds(*tip)) else {
            return Err(IngestError::Misaligned(
                "economic chain and observer share no block",
            ));
        };
        let observer_tip = view().next().expect("the view holds the anchor");
        if shared == observer_tip && observed.height > observer_tip.height {
            return Ok(Locate::Ahead);
        }
        Ok(Locate::Fork(shared))
    }

    /// Admits `record` and builds the block the source runner will execute.
    /// Nothing is applied. The prevout provider is asked only when the block
    /// holds a candidate.
    pub fn admit<P: PrevoutProvider + ?Sized>(
        &self,
        record: &RawObservation,
        provider: &mut P,
    ) -> Result<AdmittedBlock> {
        let header = record.header();
        let economic = self.config.binding.economic_header(header)?;
        let context = AdmissionContext {
            height: header.height,
            block: header.id,
            parent: header.parent,
            pow: self.config.pow,
            rules: self.config.rules,
            network: self.config.admission_network,
        };
        let mut parents = LazyParents {
            provider,
            block: header.id,
            source: None,
            failure: None,
        };
        let outcomes =
            admit_block_with_zk_frames(record.raw(), &context, &mut parents, self.zk.is_some())
                .map_err(IngestError::Admission)?;
        if let Some(why) = parents.failure {
            return Err(IngestError::PrevoutsUnavailable(why));
        }
        let authenticated = outcomes.iter().filter(|o| o.is_authenticated()).count();
        let mut refused = Vec::new();
        let mut refused_total = 0;
        for outcome in &outcomes {
            if let CandidateOutcome::Refused {
                txid,
                position,
                reason,
            } = outcome
            {
                refused_total += 1;
                if refused.len() < MAX_LISTED_REFUSALS {
                    refused.push(RefusedCandidate {
                        txid: hex_bytes(txid),
                        position: *position,
                        reason: format!("{reason:?}"),
                    });
                }
            }
        }
        let mut transactions = Vec::new();
        if authenticated > 0 {
            let relation = inspect_bitcoin_witness_binding(
                record.raw(),
                ExpectedWitnessBlock {
                    tip: Tip {
                        height: header.height,
                        id: header.id,
                    },
                    parent: header.parent,
                    rules: self.config.rules,
                },
            )
            .map_err(|e| IngestError::Admission(AdmissionError::Witness(e)))?;
            for outcome in &outcomes {
                if !outcome.is_authenticated() {
                    continue;
                }
                let raw = relation
                    .raw_transaction(outcome.position() as usize)
                    .ok_or(IngestError::Misaligned(
                        "candidate position is outside the block",
                    ))?;
                let outputs = transaction_outputs(raw)
                    .ok_or(IngestError::Misaligned("candidate outputs do not parse"))?;
                if let Some(row) = source_transaction(
                    self.config.admission_network,
                    outcome,
                    &outputs,
                    self.zk.is_some(),
                ) {
                    transactions.push(row);
                }
            }
        }
        let unrepresentable = authenticated - transactions.len();
        let submitted = transactions.len();
        let zk_items = transactions
            .iter()
            .filter(|row| row.payload.starts_with(crate::zk_verify::ZK_ROW_PREFIX))
            .count();
        let block = UnverifiedSourceBlock {
            network: self.config.binding.network,
            header: economic,
            mode: self.config.mode,
            transactions,
        };
        Ok(AdmittedBlock {
            report: BlockReport {
                observed: Tip {
                    height: header.height,
                    id: header.id,
                },
                economic_height: economic.height,
                candidates: outcomes.len(),
                authenticated,
                refused,
                refused_total,
                unrepresentable,
                submitted,
                zk_items,
                source: SourceBlockReport {
                    header: economic,
                    accepted: 0,
                    rejected: 0,
                    already_processed: 0,
                    trade_receipts: 0,
                    receipts: Vec::new(),
                },
            },
            block,
        })
    }

    /// Admits `record` and applies it to `durable`, which must sit at the
    /// block's parent. Returns the committed head and the report.
    pub fn apply<P: PrevoutProvider + ?Sized>(
        &self,
        durable: &mut DurableEconomicChain,
        record: &RawObservation,
        provider: &mut P,
    ) -> Result<(EconomicHead, BlockReport)> {
        let header = record.header();
        self.config.binding.require_anchor(durable.chain()?)?;
        let expected_parent = durable.chain()?.tip();
        if expected_parent.height.checked_add(1) != Some(header.height)
            || expected_parent.id != header.parent
        {
            return Err(IngestError::Misaligned(
                "block does not extend the economic tip",
            ));
        }
        let mut admitted = self.admit(record, provider)?;
        let head = durable.head()?;
        let (head, source) = match self.zk {
            None => durable.apply_source_unverified_block(head, &admitted.block)?,
            Some(zk) => {
                let enabled = durable
                    .chain()?
                    .config()
                    .economics
                    .source_consensus
                    .as_ref()
                    .is_some_and(|s| s.zk_verify.is_some());
                if !enabled {
                    return Err(IngestError::Misaligned(
                        "zk ingest is on but the economic config does not enable ZkVerifyV1",
                    ));
                }
                durable.apply_source_zk_unverified_block(head, &admitted.block, zk.verifier)?
            }
        };
        admitted.report.source = source;
        Ok((head, admitted.report))
    }

    /// Rolls `durable` back so its tip stands for `target` on the observed
    /// chain. A chain already at or below `target` is left alone.
    pub fn rollback_to(
        &self,
        durable: &mut DurableEconomicChain,
        target: Tip,
    ) -> Result<EconomicHead> {
        let base = self.config.binding.base;
        self.config.binding.require_anchor(durable.chain()?)?;
        if target.height < base.height || (target.height == base.height && target.id != base.id) {
            return Err(IngestError::Misaligned(
                "rollback target is below the base tip",
            ));
        }
        let economic = target;
        let tip = durable.chain()?.tip();
        let head = durable.head()?;
        if tip.height <= economic.height {
            return Ok(head);
        }
        Ok(durable.rollback_to(head, economic)?)
    }
}
