//! CRR-06: isolated migration/recovery state-machine model.
//! Boolean receipts are synthetic test inputs, never authentication.

const REGTEST: u8 = 1;
const TESTNET4: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Active,
    Frozen,
    Staged(Proposal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Proposal {
    epoch: u64,
    suite: u16,
    previous_checkpoint: [u8; 32],
    new_checkpoint: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct State {
    network: u8,
    phase: Phase,
    generation: u64,
    epoch: u64,
    suite: u16,
    next_sequence: u64,
    checkpoint: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reject {
    Network,
    Phase,
    Policy,
    Sequence,
    Checkpoint,
    Receipt,
    Overflow,
    Recovery,
}

impl State {
    fn new(network: u8, suite: u16) -> Result<Self, Reject> {
        if !matches!(network, REGTEST | TESTNET4) {
            return Err(Reject::Network);
        }
        Ok(Self {
            network,
            phase: Phase::Active,
            generation: 0,
            epoch: 1,
            suite,
            next_sequence: 0,
            checkpoint: [1; 32],
        })
    }

    fn freeze(&mut self) -> Result<(), Reject> {
        if self.phase != Phase::Active {
            return Err(Reject::Phase);
        }
        let generation = self.generation.checked_add(1).ok_or(Reject::Overflow)?;
        self.phase = Phase::Frozen;
        self.generation = generation;
        Ok(())
    }

    fn stage(&mut self, proposal: Proposal, approved_suite: u16) -> Result<(), Reject> {
        if self.phase != Phase::Frozen {
            return Err(Reject::Phase);
        }
        let epoch = self.epoch.checked_add(1).ok_or(Reject::Overflow)?;
        if proposal.epoch != epoch
            || proposal.suite != approved_suite
            || proposal.suite == self.suite
        {
            return Err(Reject::Policy);
        }
        if proposal.previous_checkpoint != self.checkpoint
            || proposal.new_checkpoint == self.checkpoint
            || proposal.new_checkpoint == [0; 32]
        {
            return Err(Reject::Checkpoint);
        }
        let generation = self.generation.checked_add(1).ok_or(Reject::Overflow)?;
        self.phase = Phase::Staged(proposal);
        self.generation = generation;
        Ok(())
    }

    // In production both receipts must be authenticated and bound to this
    // proposal, network and trusted prior head. Here they are synthetic.
    fn commit(
        &mut self,
        proposal: Proposal,
        synthetic_dual_authorization: bool,
        synthetic_durable_receipt: bool,
    ) -> Result<(), Reject> {
        if self.phase != Phase::Staged(proposal) {
            return Err(Reject::Phase);
        }
        if !synthetic_dual_authorization || !synthetic_durable_receipt {
            return Err(Reject::Receipt);
        }
        let generation = self.generation.checked_add(1).ok_or(Reject::Overflow)?;
        self.phase = Phase::Active;
        self.epoch = proposal.epoch;
        self.suite = proposal.suite;
        self.checkpoint = proposal.new_checkpoint;
        self.next_sequence = 0;
        self.generation = generation;
        Ok(())
    }

    fn admit(&mut self, revision: Revision) -> Result<(), Reject> {
        if self.phase != Phase::Active {
            return Err(Reject::Phase);
        }
        if revision.epoch != self.epoch || revision.suite != self.suite {
            return Err(Reject::Policy);
        }
        if revision.sequence != self.next_sequence {
            return Err(Reject::Sequence);
        }
        if revision.previous_checkpoint != self.checkpoint
            || revision.new_checkpoint == self.checkpoint
            || revision.new_checkpoint == [0; 32]
        {
            return Err(Reject::Checkpoint);
        }
        if !revision.synthetic_verified {
            return Err(Reject::Receipt);
        }
        let next_sequence = self.next_sequence.checked_add(1).ok_or(Reject::Overflow)?;
        let generation = self.generation.checked_add(1).ok_or(Reject::Overflow)?;
        self.next_sequence = next_sequence;
        self.generation = generation;
        self.checkpoint = revision.new_checkpoint;
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Revision {
    epoch: u64,
    suite: u16,
    sequence: u64,
    previous_checkpoint: [u8; 32],
    new_checkpoint: [u8; 32],
    synthetic_verified: bool,
}

// This deliberately models an independently trusted *complete* durable
// snapshot. It does not supply an authenticated checkpoint storage mechanism.
fn recover(candidate: State, trusted: State) -> Result<State, Reject> {
    if !matches!(trusted.network, REGTEST | TESTNET4) || candidate != trusted {
        return Err(Reject::Recovery);
    }
    Ok(candidate)
}

fn proposal(state: State) -> Proposal {
    Proposal {
        epoch: state.epoch + 1,
        suite: 2,
        previous_checkpoint: state.checkpoint,
        new_checkpoint: [2; 32],
    }
}

fn revision(state: State) -> Revision {
    Revision {
        epoch: state.epoch,
        suite: state.suite,
        sequence: state.next_sequence,
        previous_checkpoint: state.checkpoint,
        new_checkpoint: [3; 32],
        synthetic_verified: true,
    }
}

#[test]
fn test_network_only() {
    assert_eq!(State::new(0, 1), Err(Reject::Network));
    assert_eq!(State::new(255, 1), Err(Reject::Network));
    assert!(State::new(REGTEST, 1).is_ok());
    assert!(State::new(TESTNET4, 1).is_ok());
}

#[test]
fn migration_blocks_admission_and_requires_both_receipts() {
    let mut state = State::new(TESTNET4, 1).unwrap();
    let old_revision = revision(state);
    let plan = proposal(state);
    state.freeze().unwrap();
    assert_eq!(state.admit(old_revision), Err(Reject::Phase));
    let frozen = state;
    assert_eq!(state.stage(plan, 99), Err(Reject::Policy));
    assert_eq!(state, frozen);
    state.stage(plan, 2).unwrap();
    let staged = state;
    assert_eq!(state.commit(plan, false, true), Err(Reject::Receipt));
    assert_eq!(state.commit(plan, true, false), Err(Reject::Receipt));
    assert_eq!(state, staged);
    let other = Proposal {
        new_checkpoint: [9; 32],
        ..plan
    };
    assert_eq!(state.commit(other, true, true), Err(Reject::Phase));
    assert_eq!(state, staged);
    state.commit(plan, true, true).unwrap();
    assert_eq!(state.epoch, 2);
    assert_eq!(state.suite, 2);
    assert_eq!(state.next_sequence, 0);
    assert_eq!(state.generation, 3);
    let migrated = state;
    assert_eq!(state.admit(old_revision), Err(Reject::Policy));
    assert_eq!(state, migrated);
}

#[test]
fn stale_epoch_and_wrong_checkpoint_do_not_stage() {
    let mut state = State::new(REGTEST, 1).unwrap();
    state.freeze().unwrap();
    let frozen = state;
    let plan = proposal(state);
    assert_eq!(
        state.stage(Proposal { epoch: 1, ..plan }, 2),
        Err(Reject::Policy)
    );
    assert_eq!(
        state.stage(
            Proposal {
                previous_checkpoint: [0; 32],
                ..plan
            },
            2
        ),
        Err(Reject::Checkpoint)
    );
    assert_eq!(state, frozen);
}

#[test]
fn replay_and_rollback_rejected() {
    let mut state = State::new(REGTEST, 1).unwrap();
    let old = state;
    let rev = revision(state);
    state.admit(rev).unwrap();
    let trusted = state;
    assert_eq!(state.admit(rev), Err(Reject::Sequence));
    assert_eq!(state, trusted);
    assert_eq!(recover(old, trusted), Err(Reject::Recovery));
    assert_eq!(recover(trusted, trusted), Ok(trusted));
    let mut changed = trusted;
    changed.phase = Phase::Frozen;
    assert_eq!(recover(changed, trusted), Err(Reject::Recovery));
}

#[test]
fn invalid_receipts_and_overflow_are_atomic() {
    let mut state = State::new(TESTNET4, 1).unwrap();
    let before = state;
    let bad = Revision {
        synthetic_verified: false,
        ..revision(state)
    };
    assert_eq!(state.admit(bad), Err(Reject::Receipt));
    assert_eq!(state, before);
    state.generation = u64::MAX;
    let before = state;
    assert_eq!(state.freeze(), Err(Reject::Overflow));
    assert_eq!(state, before);
    assert_eq!(state.admit(revision(before)), Err(Reject::Overflow));
    assert_eq!(state, before);
}

#[test]
fn staged_recovery_preserves_freeze_and_exact_proposal() {
    let mut state = State::new(TESTNET4, 1).unwrap();
    let active = state;
    let old_revision = revision(state);
    state.freeze().unwrap();
    let frozen = state;
    let plan = proposal(state);
    state.stage(plan, 2).unwrap();
    let staged = state;
    assert_eq!(recover(active, staged), Err(Reject::Recovery));
    assert_eq!(recover(frozen, staged), Err(Reject::Recovery));
    let mut restored = recover(staged, staged).unwrap();
    assert_eq!(restored.admit(old_revision), Err(Reject::Phase));
    assert_eq!(restored.commit(plan, true, false), Err(Reject::Receipt));
    assert_eq!(restored, staged);
    restored.commit(plan, true, true).unwrap();
    assert_eq!(recover(staged, restored), Err(Reject::Recovery));
    assert_eq!(restored.commit(plan, true, true), Err(Reject::Phase));
    assert_eq!(restored.epoch, 2);
    assert_eq!(restored.checkpoint, plan.new_checkpoint);
}

#[test]
fn recovery_rejects_network_and_state_field_substitution() {
    let trusted = State::new(REGTEST, 1).unwrap();
    let candidates = [
        State {
            network: TESTNET4,
            ..trusted
        },
        State {
            generation: 1,
            ..trusted
        },
        State {
            epoch: 2,
            ..trusted
        },
        State {
            suite: 2,
            ..trusted
        },
        State {
            next_sequence: 1,
            ..trusted
        },
        State {
            checkpoint: [9; 32],
            ..trusted
        },
    ];
    for candidate in candidates {
        assert_eq!(recover(candidate, trusted), Err(Reject::Recovery));
    }
}

#[test]
fn exhaustion_cannot_partially_stage_or_commit() {
    let mut state = State::new(REGTEST, 1).unwrap();
    state.freeze().unwrap();
    let plan = proposal(state);
    state.epoch = u64::MAX;
    let before = state;
    assert_eq!(state.stage(plan, 2), Err(Reject::Overflow));
    assert_eq!(state, before);

    let mut state = State::new(REGTEST, 1).unwrap();
    state.freeze().unwrap();
    let plan = proposal(state);
    state.stage(plan, 2).unwrap();
    state.generation = u64::MAX;
    let before = state;
    assert_eq!(state.commit(plan, true, true), Err(Reject::Overflow));
    assert_eq!(state, before);
}
