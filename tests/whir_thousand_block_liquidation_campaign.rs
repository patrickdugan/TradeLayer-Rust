//! 1,000-block random-walk oracle (0.01%..0.10%/block), 10-trade + 100-trade cohorts,
//! live leveraged long & short liquidations, insurance backstop, and resiliency tests
//! on the canonical zero-dependency `EconomicState` clearing engine.

use tradelayer_core::whir_state_oracle_settlement::{
    run_thousand_block_clearing_campaign, ThousandBlockCampaignConfig,
};

#[test]
fn thousand_block_random_walk_long_liquidation_and_110_cohort_trades_conserve() {
    let cfg = ThousandBlockCampaignConfig::default();
    let rep = run_thousand_block_clearing_campaign(&cfg).expect("1000-block campaign");
    assert_eq!(rep.oracle_blocks, 1000);
    assert_eq!(rep.up_steps + rep.down_steps, 1000);
    // Exact mathematical step-size bounds: 0.01% (100 bps_x100) <= |Δp|/p <= 0.10% (1000 bps_x100)
    assert!(
        rep.min_step_bps_x100 >= 100,
        "min={}",
        rep.min_step_bps_x100
    );
    assert!(
        rep.max_step_bps_x100 <= 1000,
        "max={}",
        rep.max_step_bps_x100
    );
    assert_eq!(rep.cohort_a_trade_count, 10);
    assert_eq!(rep.cohort_b_trade_count, 100);
    assert!(rep.total_matched_trade_receipts >= 112);
    assert!(rep.funding_epochs_settled >= 40);
    assert!(rep.mark_epochs_settled >= 1000);
    assert!(
        !rep.liquidation_events.is_empty(),
        "expected at least one live liquidation event during 1000-block random walk"
    );
    assert!(
        rep.liquidation_events
            .iter()
            .any(|ev| ev.owner == "dave" && ev.status == "Closed" && ev.fill_count > 0),
        "expected leveraged long trader dave to be liquidated Closed: {:?}",
        rep.liquidation_events
    );
    assert_eq!(rep.open_positions_final, 0);
    assert_eq!(rep.locked_margin_final, 0);
    assert_eq!(rep.resting_orders_final, 0);
    assert_eq!(rep.unfunded_loss_atoms, 0);
    assert_eq!(rep.resiliency.conservation_checked_blocks, 1000);
    assert!(rep.resiliency.duplicate_txid_rejected_atomically);
    assert!(rep.resiliency.insufficient_margin_rejected_atomically);
    assert!(rep.resiliency.out_of_guard_liquidation_halted);
    assert!(rep.resiliency.insurance_backstop_covered_atoms > 0);
    assert!(rep.resiliency.midpoint_tlec_roundtrip_verified);
    assert!(rep.resiliency.final_tlec_roundtrip_verified);
    assert!(rep.tlec_final_bytes > 1000);
}

#[test]
fn thousand_block_random_walk_short_liquidation_seed_also_conserves() {
    let cfg = ThousandBlockCampaignConfig {
        seed: 0x544c_3130_3030_0002, // upward +4.14% drift liquidating leveraged short erin
        ..ThousandBlockCampaignConfig::default()
    };
    let rep = run_thousand_block_clearing_campaign(&cfg).expect("short-liquidation campaign");
    assert_eq!(rep.oracle_blocks, 1000);
    assert!(rep.min_step_bps_x100 >= 100 && rep.max_step_bps_x100 <= 1000);
    assert_eq!(rep.cohort_a_trade_count, 10);
    assert_eq!(rep.cohort_b_trade_count, 100);
    assert!(
        rep.liquidation_events
            .iter()
            .any(|ev| ev.owner == "erin" && ev.status == "Closed" && ev.fill_count > 0),
        "expected leveraged short trader erin to be liquidated Closed: {:?}",
        rep.liquidation_events
    );
    assert_eq!(rep.open_positions_final, 0);
    assert_eq!(rep.locked_margin_final, 0);
    assert_eq!(rep.resiliency.conservation_checked_blocks, 1000);
}
