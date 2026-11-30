extern crate std;

use super::*;
use mock_vault::{MockVault, MockVaultClient};
use soroban_sdk::{
    testutils::{Address as _, Ledger, MockAuth, MockAuthInvoke},
    token::{StellarAssetClient, TokenClient},
    Address, BytesN, Env, IntoVal,
};

/// USDC on Stellar has 7 decimals.
const USDC: i128 = 10_000_000;
const DAY: u64 = 86_400;
const T0: u64 = 1_800_000_000;
const BUYER_START: i128 = 1_000_000 * USDC;

struct World {
    env: Env,
    lockbox: LockboxClient<'static>,
    vault: MockVaultClient<'static>,
    usdc: TokenClient<'static>,
    buyer: Address,
    seller: Address,
    roles: Roles,
}

fn setup() -> World {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(T0);

    let admin = Address::generate(&env);
    let usdc_id = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let vault_id = env.register(MockVault, (admin.clone(), usdc_id.clone()));
    let lockbox_id = env.register(
        Lockbox,
        (admin.clone(), usdc_id.clone(), Some(vault_id.clone())),
    );

    let buyer = Address::generate(&env);
    let seller = Address::generate(&env);
    let roles = Roles {
        verifier: Address::generate(&env),
        tracker: Address::generate(&env),
        inspector: Address::generate(&env),
        arbiter: Address::generate(&env),
    };

    let mint = StellarAssetClient::new(&env, &usdc_id);
    mint.mint(&buyer, &BUYER_START);
    mint.mint(&admin, &(10_000 * USDC)); // pays simulated yield into the vault

    let lockbox = LockboxClient::new(&env, &lockbox_id);
    lockbox.set_approved(&buyer, &true);
    lockbox.set_approved(&seller, &true);

    World {
        usdc: TokenClient::new(&env, &usdc_id),
        vault: MockVaultClient::new(&env, &vault_id),
        lockbox,
        env,
        buyer,
        seller,
        roles,
    }
}

impl World {
    fn hash(&self, n: u8) -> BytesN<32> {
        BytesN::from_array(&self.env, &[n; 32])
    }

    /// 50% advance, ship within 2 days, settle within 10, 1-day dispute
    /// window, 3 days for the arbiter, yield on.
    fn terms(&self, cap: i128, floor: i128, default_amount: i128) -> Terms {
        Terms {
            cap: cap * USDC,
            advance_bps: 5_000,
            floor: floor * USDC,
            default_amount: default_amount * USDC,
            ship_by: T0 + 2 * DAY,
            settle_by: T0 + 10 * DAY,
            dispute_window: DAY,
            arbiter_window: 3 * DAY,
            use_vault: true,
            terms_hash: self.hash(1),
        }
    }

    /// Buyer proposes and funds, seller accepts.
    fn open(&self, cap: i128, floor: i128, default_amount: i128) -> u64 {
        let id = self.propose(&self.roles, &self.terms(cap, floor, default_amount));
        self.lockbox.accept(&id);
        id
    }

    fn propose(&self, roles: &Roles, terms: &Terms) -> u64 {
        self.lockbox.open(&self.buyer, &self.seller, roles, terms)
    }

    /// Ship and post both verification factors.
    fn ship_and_verify(&self, id: u64) {
        self.lockbox.ship(&id, &self.hash(2));
        self.lockbox.confirm_documents(&id, &self.hash(3));
        self.lockbox.confirm_arrival(&id, &self.hash(4));
    }

    fn at(&self, t: u64) {
        self.env.ledger().set_timestamp(t);
    }

    fn state(&self, id: u64) -> State {
        self.lockbox.get(&id).state
    }
}

#[test]
fn fixed_price_trade_pays_seller_in_full_and_buyer_keeps_the_yield() {
    let w = setup();
    // Fixed price: floor == default == cap, so the only valid outcome is 100k.
    let id = w.open(100_000, 100_000, 100_000);
    assert_eq!(w.usdc.balance(&w.buyer), BUYER_START - 100_000 * USDC);

    w.lockbox.ship(&id, &w.hash(2));
    assert_eq!(w.usdc.balance(&w.seller), 50_000 * USDC);
    assert_eq!(w.usdc.balance(&w.vault.address), 50_000 * USDC);
    assert_eq!(w.usdc.balance(&w.lockbox.address), 0);

    w.lockbox.confirm_documents(&id, &w.hash(3));
    w.lockbox.confirm_arrival(&id, &w.hash(4));
    // Six weeks at 4.5% on 50k: 50,000 * 0.045 * 42 / 365 = 258.90.
    w.vault.add_yield(&(259 * USDC));

    w.at(T0 + 5 * DAY);
    w.lockbox.settle(&id, &(100_000 * USDC), &w.hash(5));
    w.at(T0 + 6 * DAY);
    assert_eq!(w.lockbox.payout(&id), (50_000 * USDC, 259 * USDC));

    assert_eq!(w.usdc.balance(&w.seller), 100_000 * USDC);
    assert_eq!(w.usdc.balance(&w.buyer), BUYER_START - 100_000 * USDC + 259 * USDC);
    assert_eq!(w.state(id), State::Paid);
}

#[test]
fn quality_adjusted_trade_refunds_the_difference_to_the_buyer() {
    let w = setup();
    // Flowers: up to 100k for top grade, never less than 60k, 80k if no report.
    let id = w.open(100_000, 60_000, 80_000);
    w.ship_and_verify(id);

    w.at(T0 + 3 * DAY);
    w.lockbox.settle(&id, &(85_000 * USDC), &w.hash(5));
    w.at(T0 + 4 * DAY);
    assert_eq!(w.lockbox.payout(&id), (35_000 * USDC, 15_000 * USDC));

    assert_eq!(w.usdc.balance(&w.seller), 85_000 * USDC);
    assert_eq!(w.usdc.balance(&w.buyer), BUYER_START - 85_000 * USDC);
}

#[test]
fn inspector_cannot_post_an_amount_outside_the_agreed_bounds() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);
    w.ship_and_verify(id);

    let too_low = w.lockbox.try_settle(&id, &(59_999 * USDC), &w.hash(5));
    assert_eq!(too_low, Err(Ok(Error::OutOfBounds)));
    let too_high = w.lockbox.try_settle(&id, &(100_001 * USDC), &w.hash(5));
    assert_eq!(too_high, Err(Ok(Error::OutOfBounds)));
    assert_eq!(w.state(id), State::InTransit);
}

#[test]
fn settlement_needs_both_verification_factors() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);
    w.lockbox.ship(&id, &w.hash(2));
    let amount = 90_000 * USDC;

    assert_eq!(w.lockbox.try_settle(&id, &amount, &w.hash(5)), Err(Ok(Error::NotVerified)));
    w.lockbox.confirm_documents(&id, &w.hash(3));
    assert_eq!(w.lockbox.try_settle(&id, &amount, &w.hash(5)), Err(Ok(Error::NotVerified)));
    w.lockbox.confirm_arrival(&id, &w.hash(4));
    w.lockbox.settle(&id, &amount, &w.hash(5));
    assert_eq!(w.state(id), State::Settled);
}

#[test]
fn only_the_named_inspector_can_set_the_price() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);
    w.ship_and_verify(id);

    // The buyer signs a settle call at the floor. It must not go through.
    let amount = 60_000 * USDC;
    let evidence = w.hash(5);
    let attempt = w
        .lockbox
        .mock_auths(&[MockAuth {
            address: &w.buyer,
            invoke: &MockAuthInvoke {
                contract: &w.lockbox.address,
                fn_name: "settle",
                args: (id, amount, evidence.clone()).into_val(&w.env),
                sub_invokes: &[],
            },
        }])
        .try_settle(&id, &amount, &evidence);
    assert!(attempt.is_err());
    assert_eq!(w.state(id), State::InTransit);

    // The identical call signed by the inspector is accepted.
    w.lockbox
        .mock_auths(&[MockAuth {
            address: &w.roles.inspector,
            invoke: &MockAuthInvoke {
                contract: &w.lockbox.address,
                fn_name: "settle",
                args: (id, amount, evidence.clone()).into_val(&w.env),
                sub_invokes: &[],
            },
        }])
        .settle(&id, &amount, &evidence);
    assert_eq!(w.state(id), State::Settled);
}

#[test]
fn no_shipment_by_the_deadline_returns_everything_to_the_buyer() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);

    assert_eq!(w.lockbox.try_expire(&id), Err(Ok(Error::TooEarly)));
    w.at(T0 + 2 * DAY + 1);
    w.lockbox.expire(&id);

    assert_eq!(w.usdc.balance(&w.buyer), BUYER_START);
    assert_eq!(w.state(id), State::Refunded);
    assert_eq!(w.lockbox.try_ship(&id, &w.hash(2)), Err(Ok(Error::WrongState)));
}

#[test]
fn silent_inspector_falls_back_to_the_default_amount() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);
    w.ship_and_verify(id);

    assert_eq!(w.lockbox.try_expire(&id), Err(Ok(Error::TooEarly)));
    w.at(T0 + 10 * DAY + 1);
    w.lockbox.expire(&id);
    // The fallback can itself be disputed, so the window runs first.
    assert_eq!(w.lockbox.try_payout(&id), Err(Ok(Error::TooEarly)));
    w.at(T0 + 11 * DAY + 1);
    assert_eq!(w.lockbox.payout(&id), (30_000 * USDC, 20_000 * USDC));

    assert_eq!(w.usdc.balance(&w.seller), 80_000 * USDC);
    assert_eq!(w.usdc.balance(&w.buyer), BUYER_START - 80_000 * USDC);
}

#[test]
fn default_is_not_paid_for_goods_that_never_verifiably_arrived() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);
    // Shipped, advance paid, and then nothing: no documents, no arrival.
    w.lockbox.ship(&id, &w.hash(2));

    w.at(T0 + 10 * DAY + 1);
    w.lockbox.expire(&id);
    assert_eq!(w.lockbox.get(&id).final_amount, 50_000 * USDC);
    w.at(T0 + 11 * DAY + 1);
    // The seller keeps the advance and nothing more. The balance goes back.
    assert_eq!(w.lockbox.payout(&id), (0, 50_000 * USDC));
    assert_eq!(w.usdc.balance(&w.seller), 50_000 * USDC);
    assert_eq!(w.usdc.balance(&w.buyer), BUYER_START - 50_000 * USDC);
}

#[test]
fn silent_arbiter_cannot_strand_a_disputed_trade() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);
    w.ship_and_verify(id);
    w.at(T0 + 3 * DAY);
    w.lockbox.settle(&id, &(95_000 * USDC), &w.hash(5));
    w.lockbox.dispute(&id, &w.buyer, &w.hash(6));

    // The arbiter has three days and uses none of them.
    w.at(T0 + 5 * DAY);
    assert_eq!(w.lockbox.try_expire(&id), Err(Ok(Error::TooEarly)));
    w.at(T0 + 6 * DAY + 1);
    w.lockbox.expire(&id);

    // Arrival was verified, so the trade falls back to the agreed default.
    assert_eq!(w.lockbox.payout(&id), (30_000 * USDC, 20_000 * USDC));
    assert_eq!(w.state(id), State::Paid);
}

#[test]
fn an_early_dispute_cannot_keep_the_verification_factors_out() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);
    w.lockbox.ship(&id, &w.hash(2));
    // The buyer disputes the moment the goods ship, before any factor is in.
    w.lockbox.dispute(&id, &w.buyer, &w.hash(6));

    // The verifier and tracker can still do their jobs.
    w.lockbox.confirm_documents(&id, &w.hash(3));
    w.lockbox.confirm_arrival(&id, &w.hash(4));

    // The arbiter never rules. Arrival is on record, so the default applies,
    // not "advance only".
    w.at(T0 + 3 * DAY + 1);
    w.lockbox.expire(&id);
    assert_eq!(w.lockbox.get(&id).final_amount, 80_000 * USDC);
    assert_eq!(w.lockbox.payout(&id), (30_000 * USDC, 20_000 * USDC));
}

#[test]
fn nothing_moves_until_the_seller_accepts_the_terms() {
    let w = setup();
    let id = w.propose(&w.roles, &w.terms(100_000, 60_000, 80_000));
    assert_eq!(w.state(id), State::Proposed);
    assert_eq!(w.lockbox.try_ship(&id, &w.hash(2)), Err(Ok(Error::WrongState)));

    // The buyer can walk away from an unaccepted proposal at any time.
    w.lockbox.cancel(&id);
    assert_eq!(w.usdc.balance(&w.buyer), BUYER_START);
    assert_eq!(w.lockbox.try_accept(&id), Err(Ok(Error::WrongState)));
}

#[test]
fn roles_must_be_independent_of_each_other_and_of_the_parties() {
    let w = setup();
    let terms = w.terms(100_000, 60_000, 80_000);

    // One key supplying both verification factors.
    let mut roles = w.roles.clone();
    roles.tracker = roles.verifier.clone();
    let attempt = w.lockbox.try_open(&w.buyer, &w.seller, &roles, &terms);
    assert_eq!(attempt, Err(Ok(Error::BadTerms)));

    // The buyer naming itself arbiter.
    let mut roles = w.roles.clone();
    roles.arbiter = w.buyer.clone();
    let attempt = w.lockbox.try_open(&w.buyer, &w.seller, &roles, &terms);
    assert_eq!(attempt, Err(Ok(Error::BadTerms)));

    // The buyer as inspector is allowed: its number is bounded and disputable.
    let mut roles = w.roles.clone();
    roles.inspector = w.buyer.clone();
    w.propose(&roles, &terms);
}

#[test]
fn yield_is_a_per_trade_choice() {
    let w = setup();
    // An air-freight trade: two days in the box is not worth a vault.
    let mut terms = w.terms(100_000, 60_000, 80_000);
    terms.use_vault = false;
    let id = w.propose(&w.roles, &terms);
    w.lockbox.accept(&id);
    w.ship_and_verify(id);

    assert_eq!(w.usdc.balance(&w.vault.address), 0);
    assert_eq!(w.usdc.balance(&w.lockbox.address), 50_000 * USDC);

    w.at(T0 + 3 * DAY);
    w.lockbox.settle(&id, &(85_000 * USDC), &w.hash(5));
    w.at(T0 + 4 * DAY);
    assert_eq!(w.lockbox.payout(&id), (35_000 * USDC, 15_000 * USDC));
}

#[test]
fn dispute_freezes_the_payout_until_the_arbiter_rules() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);
    w.ship_and_verify(id);
    w.at(T0 + 3 * DAY);
    w.lockbox.settle(&id, &(85_000 * USDC), &w.hash(5));

    // Inside the dispute window nothing can be paid out.
    assert_eq!(w.lockbox.try_payout(&id), Err(Ok(Error::TooEarly)));

    w.lockbox.dispute(&id, &w.buyer, &w.hash(6));
    w.at(T0 + 5 * DAY);
    assert_eq!(w.lockbox.try_payout(&id), Err(Ok(Error::WrongState)));

    // The arbiter may go below the floor, but not below the advance already paid.
    assert_eq!(
        w.lockbox.try_resolve(&id, &(49_999 * USDC)),
        Err(Ok(Error::OutOfBounds))
    );
    w.lockbox.resolve(&id, &(55_000 * USDC));
    assert_eq!(w.lockbox.payout(&id), (5_000 * USDC, 45_000 * USDC));
    assert_eq!(w.usdc.balance(&w.seller), 55_000 * USDC);
}

#[test]
fn dispute_is_rejected_once_the_window_has_closed() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);
    w.ship_and_verify(id);
    w.at(T0 + 3 * DAY);
    w.lockbox.settle(&id, &(85_000 * USDC), &w.hash(5));

    w.at(T0 + 4 * DAY);
    assert_eq!(
        w.lockbox.try_dispute(&id, &w.buyer, &w.hash(6)),
        Err(Ok(Error::TooLate))
    );
    // A stranger cannot dispute at all.
    let stranger = Address::generate(&w.env);
    assert_eq!(
        w.lockbox.try_dispute(&id, &stranger, &w.hash(6)),
        Err(Ok(Error::NotParty))
    );
}

#[test]
fn closed_vault_delays_the_payout_but_not_the_decision() {
    let w = setup();
    let id = w.open(100_000, 60_000, 80_000);
    w.ship_and_verify(id);
    w.at(T0 + 3 * DAY);
    w.lockbox.settle(&id, &(85_000 * USDC), &w.hash(5));
    w.at(T0 + 4 * DAY);

    // Redemptions are shut (a fund cut-off, a drained pool).
    w.vault.set_open(&false);
    assert!(w.lockbox.try_payout(&id).is_err());

    // Nothing moved and the outcome is unchanged: 85k is still owed.
    let trade = w.lockbox.get(&id);
    assert_eq!(trade.state, State::Settled);
    assert_eq!(trade.final_amount, 85_000 * USDC);
    assert_eq!(trade.shares, 50_000 * USDC);
    assert_eq!(w.usdc.balance(&w.seller), 50_000 * USDC);

    // The window reopens and the same call goes through.
    w.vault.set_open(&true);
    assert_eq!(w.lockbox.payout(&id), (35_000 * USDC, 15_000 * USDC));
}

#[test]
fn counterparties_outside_the_walled_garden_cannot_trade() {
    let w = setup();
    w.lockbox.set_approved(&w.seller, &false);
    let attempt = w.lockbox.try_open(
        &w.buyer,
        &w.seller,
        &w.roles,
        &w.terms(100_000, 60_000, 80_000),
    );
    assert_eq!(attempt, Err(Ok(Error::NotApproved)));
    assert_eq!(w.usdc.balance(&w.buyer), BUYER_START);
}

#[test]
fn terms_that_could_settle_below_the_advance_are_rejected() {
    let w = setup();
    // 50% advance on 100k is 50k, so a 40k floor is incoherent.
    let attempt = w.lockbox.try_open(
        &w.buyer,
        &w.seller,
        &w.roles,
        &w.terms(100_000, 40_000, 80_000),
    );
    assert_eq!(attempt, Err(Ok(Error::BadTerms)));
}
