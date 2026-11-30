//! Digital Lockbox: a conditional payment for commodity trades.
//!
//! The buyer locks a *cap* (the most the trade can cost). The seller gets an
//! advance at shipment. On arrival a named inspector posts the *final amount*,
//! which must sit inside bounds both sides agreed up front. The seller is paid
//! the final amount, the buyer gets back the difference plus any yield.
//!
//! Fixed-price, quality-adjusted and market-on-arrival trades are the same
//! flow with different bounds, so there is one contract and no per-commodity
//! code.
//!
//! What the contract enforces: custody, who may move the trade forward, the
//! price bounds, the deadlines, and the split of funds. What it does not know:
//! whether a bill of lading is genuine or the roses arrived fresh. Those are
//! judgements made off-chain by the named roles, and recorded here as hashes.
#![no_std]

use soroban_sdk::{
    contract, contractclient, contracterror, contractevent, contractimpl, contracttype, token,
    Address, BytesN, Env,
};

#[cfg(test)]
mod test;

const BPS: i128 = 10_000;
/// Ledgers per day at ~5s closes. Used only to keep storage alive.
const DAY_IN_LEDGERS: u32 = 17_280;

/// The yield venue, reduced to the two calls the Lockbox needs.
#[contractclient(name = "VaultClient")]
pub trait Vault {
    fn deposit(env: Env, from: Address, amount: i128) -> i128;
    fn redeem(env: Env, from: Address, shares: i128) -> i128;
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    NotFound = 1,
    WrongState = 2,
    NotApproved = 3,
    BadTerms = 4,
    TooLate = 5,
    TooEarly = 6,
    NotVerified = 7,
    OutOfBounds = 8,
    NotParty = 9,
    VaultShortfall = 10,
}

/// Commercial terms, fixed when the buyer funds the trade.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Terms {
    /// Maximum price. This is what the buyer locks.
    pub cap: i128,
    /// Share of the cap paid to the seller at shipment, in basis points.
    pub advance_bps: u32,
    /// Lowest amount the inspector may post. Never below the advance.
    pub floor: i128,
    /// What the seller is paid if the goods verifiably arrived but nobody
    /// posted a final amount in time.
    pub default_amount: i128,
    /// Unix time. No shipment by then and the buyer can take everything back.
    pub ship_by: u64,
    /// Unix time. No settlement by then and the fallback applies.
    pub settle_by: u64,
    /// Seconds after settlement in which either side can dispute.
    pub dispute_window: u64,
    /// Seconds the arbiter has to rule before the fallback amount applies.
    pub arbiter_window: u64,
    /// Put the escrowed balance in the yield vault. Off for short transits.
    pub use_vault: bool,
    /// Hash of the signed sales contract, including the pricing rule.
    pub terms_hash: BytesN<32>,
}

/// Who is trusted for what. In V1 Agridex runs most of these keys; naming them
/// per trade is what lets that change corridor by corridor.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Roles {
    /// Checks documents: booking, then the bill of lading or air waybill.
    pub verifier: Address,
    /// Posts arrival, fed by carrier and tracking APIs.
    pub tracker: Address,
    /// Posts the final amount: an inspection firm, a price feed, or the buyer.
    pub inspector: Address,
    /// Resolves disputes.
    pub arbiter: Address,
}

#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum State {
    /// Buyer has locked the cap; the seller has not accepted the terms yet.
    Proposed,
    Funded,
    InTransit,
    Settled,
    Disputed,
    Paid,
    Refunded,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Trade {
    pub buyer: Address,
    pub seller: Address,
    pub roles: Roles,
    pub terms: Terms,
    pub state: State,
    /// Paid to the seller at shipment.
    pub advance: i128,
    pub docs_ok: bool,
    pub arrived: bool,
    /// Total the seller earns on this trade, advance included.
    pub final_amount: i128,
    /// Earliest time `payout` may run.
    pub payable_at: u64,
    /// While disputed: when the arbiter's time runs out.
    pub dispute_deadline: u64,
    /// Vault shares held for this trade. Zero when no vault is configured.
    pub shares: i128,
}

#[contracttype]
enum Key {
    Admin,
    Token,
    Vault,
    NextId,
    Approved(Address),
    Trade(u64),
}

#[contractevent]
pub struct Opened {
    #[topic]
    pub id: u64,
    pub buyer: Address,
    pub seller: Address,
    pub cap: i128,
}

#[contractevent]
pub struct Accepted {
    #[topic]
    pub id: u64,
}

#[contractevent]
pub struct Shipped {
    #[topic]
    pub id: u64,
    pub advance: i128,
    pub doc_hash: BytesN<32>,
}

#[contractevent]
pub struct Attested {
    #[topic]
    pub id: u64,
    pub arrival: bool,
    pub evidence: BytesN<32>,
}

#[contractevent]
pub struct Settled {
    #[topic]
    pub id: u64,
    pub final_amount: i128,
    pub payable_at: u64,
}

#[contractevent]
pub struct Disputed {
    #[topic]
    pub id: u64,
    pub by: Address,
    pub reason: BytesN<32>,
}

#[contractevent]
pub struct PaidOut {
    #[topic]
    pub id: u64,
    pub to_seller: i128,
    pub to_buyer: i128,
}

#[contractevent]
pub struct Refunded {
    #[topic]
    pub id: u64,
    pub amount: i128,
}

#[contract]
pub struct Lockbox;

#[contractimpl]
impl Lockbox {
    /// `token` is the settlement asset (USDC). `vault` is optional: without it
    /// escrowed funds simply sit in the contract.
    pub fn __constructor(env: Env, admin: Address, token: Address, vault: Option<Address>) {
        let s = env.storage().instance();
        s.set(&Key::Admin, &admin);
        s.set(&Key::Token, &token);
        if let Some(v) = vault {
            s.set(&Key::Vault, &v);
        }
        s.set(&Key::NextId, &1u64);
    }

    /// The walled garden: only counterparties Agridex has onboarded can trade.
    pub fn set_approved(env: Env, who: Address, approved: bool) {
        let admin: Address = env.storage().instance().get(&Key::Admin).unwrap();
        admin.require_auth();
        let key = Key::Approved(who);
        env.storage().persistent().set(&key, &approved);
        keep_alive(&env, &key);
    }

    /// Buyer proposes a trade and locks the cap. Nothing can move until the
    /// seller accepts the same terms and roles with `accept`.
    pub fn open(
        env: Env,
        buyer: Address,
        seller: Address,
        roles: Roles,
        terms: Terms,
    ) -> Result<u64, Error> {
        buyer.require_auth();
        if !is_approved(&env, &buyer) || !is_approved(&env, &seller) {
            return Err(Error::NotApproved);
        }
        if terms.cap <= 0 || terms.advance_bps as i128 > BPS {
            return Err(Error::BadTerms);
        }
        // The two verification factors must come from different keys, and
        // neither party may verify, track or arbitrate its own trade. The
        // inspector is left free: a buyer may inspect, subject to dispute.
        let r = &roles;
        let independent = r.verifier != r.tracker
            && [&r.verifier, &r.tracker, &r.arbiter].iter().all(|k| **k != buyer && **k != seller);
        if !independent {
            return Err(Error::BadTerms);
        }
        let advance = terms.cap * terms.advance_bps as i128 / BPS;
        // advance <= floor <= default <= cap. The advance is never clawed
        // back, so nothing may settle below it.
        let ordered = advance <= terms.floor
            && terms.floor <= terms.default_amount
            && terms.default_amount <= terms.cap;
        let now = env.ledger().timestamp();
        if !ordered || terms.ship_by <= now || terms.settle_by <= terms.ship_by {
            return Err(Error::BadTerms);
        }

        token(&env).transfer(&buyer, &env.current_contract_address(), &terms.cap);

        let s = env.storage().instance();
        let id: u64 = s.get(&Key::NextId).unwrap();
        s.set(&Key::NextId, &(id + 1));

        Opened { id, buyer: buyer.clone(), seller: seller.clone(), cap: terms.cap }.publish(&env);
        save(
            &env,
            id,
            &Trade {
                buyer,
                seller,
                roles,
                terms,
                state: State::Proposed,
                advance,
                docs_ok: false,
                arrived: false,
                final_amount: 0,
                payable_at: 0,
                dispute_deadline: 0,
                shares: 0,
            },
        );
        Ok(id)
    }

    /// Seller signs the terms and the named roles. This is what makes the
    /// bounds something both sides agreed to, on-chain.
    pub fn accept(env: Env, id: u64) -> Result<(), Error> {
        let mut t = load(&env, id)?;
        t.seller.require_auth();
        if t.state != State::Proposed {
            return Err(Error::WrongState);
        }
        t.state = State::Funded;
        Accepted { id }.publish(&env);
        save(&env, id, &t);
        Ok(())
    }

    /// Buyer withdraws a proposal the seller has not accepted.
    pub fn cancel(env: Env, id: u64) -> Result<(), Error> {
        let mut t = load(&env, id)?;
        t.buyer.require_auth();
        if t.state != State::Proposed {
            return Err(Error::WrongState);
        }
        token(&env).transfer(&env.current_contract_address(), &t.buyer, &t.terms.cap);
        t.state = State::Refunded;
        Refunded { id, amount: t.terms.cap }.publish(&env);
        save(&env, id, &t);
        Ok(())
    }

    /// Verifier confirms the goods have shipped. Pays the advance and moves
    /// the rest into the vault.
    pub fn ship(env: Env, id: u64, doc_hash: BytesN<32>) -> Result<(), Error> {
        let mut t = load(&env, id)?;
        t.roles.verifier.require_auth();
        if t.state != State::Funded {
            return Err(Error::WrongState);
        }
        if env.ledger().timestamp() > t.terms.ship_by {
            return Err(Error::TooLate);
        }

        let me = env.current_contract_address();
        let tok = token(&env);
        if t.advance > 0 {
            tok.transfer(&me, &t.seller, &t.advance);
        }
        let held = t.terms.cap - t.advance;
        if let Some(vault) = env.storage().instance().get::<_, Address>(&Key::Vault) {
            if t.terms.use_vault && held > 0 {
                let expires = env.ledger().sequence() + 100;
                tok.approve(&me, &vault, &held, &expires);
                t.shares = VaultClient::new(&env, &vault).deposit(&me, &held);
            }
        }

        t.state = State::InTransit;
        Shipped { id, advance: t.advance, doc_hash }.publish(&env);
        save(&env, id, &t);
        Ok(())
    }

    /// Factor one: the title document checks out.
    pub fn confirm_documents(env: Env, id: u64, doc_hash: BytesN<32>) -> Result<(), Error> {
        let mut t = load(&env, id)?;
        t.roles.verifier.require_auth();
        if !verifiable(&t) {
            return Err(Error::WrongState);
        }
        t.docs_ok = true;
        Attested { id, arrival: false, evidence: doc_hash }.publish(&env);
        save(&env, id, &t);
        Ok(())
    }

    /// Factor two: an independent source says the shipment arrived.
    pub fn confirm_arrival(env: Env, id: u64, evidence: BytesN<32>) -> Result<(), Error> {
        let mut t = load(&env, id)?;
        t.roles.tracker.require_auth();
        if !verifiable(&t) {
            return Err(Error::WrongState);
        }
        t.arrived = true;
        Attested { id, arrival: true, evidence }.publish(&env);
        save(&env, id, &t);
        Ok(())
    }

    /// Inspector posts the final amount. Needs both factors, and the amount
    /// must be inside the bounds agreed at funding.
    pub fn settle(
        env: Env,
        id: u64,
        final_amount: i128,
        evidence: BytesN<32>,
    ) -> Result<(), Error> {
        let mut t = load(&env, id)?;
        t.roles.inspector.require_auth();
        if t.state != State::InTransit {
            return Err(Error::WrongState);
        }
        if !(t.docs_ok && t.arrived) {
            return Err(Error::NotVerified);
        }
        let now = env.ledger().timestamp();
        if now > t.terms.settle_by {
            return Err(Error::TooLate);
        }
        if final_amount < t.terms.floor || final_amount > t.terms.cap {
            return Err(Error::OutOfBounds);
        }

        t.final_amount = final_amount;
        t.payable_at = now + t.terms.dispute_window;
        t.state = State::Settled;
        Attested { id, arrival: false, evidence }.publish(&env);
        Settled { id, final_amount, payable_at: t.payable_at }.publish(&env);
        save(&env, id, &t);
        Ok(())
    }

    /// Either party can freeze the trade: any time in transit, or after
    /// settlement while the dispute window is open.
    pub fn dispute(env: Env, id: u64, by: Address, reason: BytesN<32>) -> Result<(), Error> {
        let mut t = load(&env, id)?;
        by.require_auth();
        if by != t.buyer && by != t.seller {
            return Err(Error::NotParty);
        }
        match t.state {
            State::InTransit => {}
            State::Settled if env.ledger().timestamp() < t.payable_at => {}
            State::Settled => return Err(Error::TooLate),
            _ => return Err(Error::WrongState),
        }
        t.state = State::Disputed;
        t.dispute_deadline = env.ledger().timestamp() + t.terms.arbiter_window;
        Disputed { id, by, reason }.publish(&env);
        save(&env, id, &t);
        Ok(())
    }

    /// Arbiter ends a dispute. Bounded by what is still in the box: the
    /// advance has left, so the range is advance..=cap.
    pub fn resolve(env: Env, id: u64, final_amount: i128) -> Result<(), Error> {
        let mut t = load(&env, id)?;
        t.roles.arbiter.require_auth();
        if t.state != State::Disputed {
            return Err(Error::WrongState);
        }
        if final_amount < t.advance || final_amount > t.terms.cap {
            return Err(Error::OutOfBounds);
        }
        t.final_amount = final_amount;
        t.payable_at = env.ledger().timestamp();
        t.state = State::Settled;
        Settled { id, final_amount, payable_at: t.payable_at }.publish(&env);
        save(&env, id, &t);
        Ok(())
    }

    /// Anyone can call this once a deadline has passed, so funds can never be
    /// stranded by a silent counterparty, inspector or arbiter.
    pub fn expire(env: Env, id: u64) -> Result<(), Error> {
        let mut t = load(&env, id)?;
        let now = env.ledger().timestamp();
        match t.state {
            // Never shipped: the buyer takes everything back.
            State::Proposed | State::Funded => {
                if now <= t.terms.ship_by {
                    return Err(Error::TooEarly);
                }
                token(&env).transfer(&env.current_contract_address(), &t.buyer, &t.terms.cap);
                t.state = State::Refunded;
                Refunded { id, amount: t.terms.cap }.publish(&env);
            }
            // Shipped, but nobody posted a price in time. The fallback can
            // still be disputed, so the window runs from here.
            State::InTransit => {
                if now <= t.terms.settle_by {
                    return Err(Error::TooEarly);
                }
                t.final_amount = fallback_amount(&t);
                t.payable_at = now + t.terms.dispute_window;
                t.state = State::Settled;
                Settled { id, final_amount: t.final_amount, payable_at: t.payable_at }.publish(&env);
            }
            // Disputed, and the arbiter let the deadline pass. Final.
            State::Disputed => {
                if now <= t.dispute_deadline {
                    return Err(Error::TooEarly);
                }
                t.final_amount = fallback_amount(&t);
                t.payable_at = now;
                t.state = State::Settled;
                Settled { id, final_amount: t.final_amount, payable_at: now }.publish(&env);
            }
            _ => return Err(Error::WrongState),
        }
        save(&env, id, &t);
        Ok(())
    }

    /// Move the money. Separate from `settle` on purpose: the amounts are
    /// already final, so if the vault cannot redeem right now this call fails
    /// and is simply retried later. Returns (to_seller, to_buyer).
    pub fn payout(env: Env, id: u64) -> Result<(i128, i128), Error> {
        let mut t = load(&env, id)?;
        if t.state != State::Settled {
            return Err(Error::WrongState);
        }
        if env.ledger().timestamp() < t.payable_at {
            return Err(Error::TooEarly);
        }

        let me = env.current_contract_address();
        let tok = token(&env);
        let mut available = t.terms.cap - t.advance;
        if t.shares > 0 {
            // Count what actually arrived, not what the vault says it sent.
            let vault: Address = env.storage().instance().get(&Key::Vault).unwrap();
            let before = tok.balance(&me);
            VaultClient::new(&env, &vault).redeem(&me, &t.shares);
            available = tok.balance(&me) - before;
            t.shares = 0;
        }

        let to_seller = t.final_amount - t.advance;
        if available < to_seller {
            // The vault lost money. Fail rather than short the seller
            // silently. The prototype has no way to allocate that loss; who
            // bears it is a product decision.
            return Err(Error::VaultShortfall);
        }
        // The buyer receives the unspent part of the cap and all the yield.
        let to_buyer = available - to_seller;

        if to_seller > 0 {
            tok.transfer(&me, &t.seller, &to_seller);
        }
        if to_buyer > 0 {
            tok.transfer(&me, &t.buyer, &to_buyer);
        }

        t.state = State::Paid;
        PaidOut { id, to_seller, to_buyer }.publish(&env);
        save(&env, id, &t);
        Ok((to_seller, to_buyer))
    }

    pub fn get(env: Env, id: u64) -> Result<Trade, Error> {
        load(&env, id)
    }
}

fn token(env: &Env) -> token::Client<'_> {
    let addr: Address = env.storage().instance().get(&Key::Token).unwrap();
    token::Client::new(env, &addr)
}

fn is_approved(env: &Env, who: &Address) -> bool {
    env.storage().persistent().get(&Key::Approved(who.clone())).unwrap_or(false)
}

/// The two factors can be posted in transit and also while disputed.
/// Otherwise a party could dispute straight after shipment to keep the
/// factors out, and turn the fallback into "advance only".
fn verifiable(t: &Trade) -> bool {
    matches!(t.state, State::InTransit | State::Disputed)
}

/// What a trade settles at when the people who should decide do not: the
/// agreed default if both factors confirm the goods arrived, and otherwise
/// only the advance the seller already holds, so the balance returns to the
/// buyer.
fn fallback_amount(t: &Trade) -> i128 {
    if t.docs_ok && t.arrived {
        t.terms.default_amount
    } else {
        t.advance
    }
}

fn load(env: &Env, id: u64) -> Result<Trade, Error> {
    env.storage().persistent().get(&Key::Trade(id)).ok_or(Error::NotFound)
}

fn save(env: &Env, id: u64, trade: &Trade) {
    let key = Key::Trade(id);
    env.storage().persistent().set(&key, trade);
    keep_alive(env, &key);
}

/// Soroban archives state whose lifetime runs out. On mainnet a persistent
/// entry lives at least ~120 days and can be extended to ~180, so most trades
/// need nothing. The prototype extends to the maximum on every write to
/// measure what that costs. Production should extend only when `settle_by`
/// is further out than the default, with a keeper for the longest tenors.
fn keep_alive(env: &Env, key: &Key) {
    let max = env.storage().max_ttl();
    let threshold = max - DAY_IN_LEDGERS;
    env.storage().persistent().extend_ttl(key, threshold, max);
    env.storage().instance().extend_ttl(threshold, max);
}
