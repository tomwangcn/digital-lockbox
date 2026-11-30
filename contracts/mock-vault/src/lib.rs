//! A stand-in for the yield venue. It is not a product design.
//!
//! It exists so the Lockbox can be tested against the two behaviours of a real
//! yield instrument that matter for escrow: the share price moves, and
//! redemptions are not always open (cut-off times, T+1 funds, thin pools).
#![no_std]

use soroban_sdk::{contract, contractimpl, contracttype, token, Address, Env};

#[contracttype]
enum Key {
    Admin,
    Token,
    Open,
    TotalShares,
    TotalAssets,
    Shares(Address),
}

#[contract]
pub struct MockVault;

#[contractimpl]
impl MockVault {
    pub fn __constructor(env: Env, admin: Address, token: Address) {
        let s = env.storage().instance();
        s.set(&Key::Admin, &admin);
        s.set(&Key::Token, &token);
        s.set(&Key::Open, &true);
        s.set(&Key::TotalShares, &0i128);
        s.set(&Key::TotalAssets, &0i128);
    }

    /// Pull `amount` from `from` (which must have approved this contract) and
    /// mint shares at the current share price.
    pub fn deposit(env: Env, from: Address, amount: i128) -> i128 {
        from.require_auth();
        assert!(amount > 0, "amount must be positive");
        let s = env.storage().instance();
        let total_shares: i128 = s.get(&Key::TotalShares).unwrap();
        let total_assets: i128 = s.get(&Key::TotalAssets).unwrap();
        let shares = if total_shares == 0 {
            amount
        } else {
            amount * total_shares / total_assets
        };

        let me = env.current_contract_address();
        token(&env).transfer_from(&me, &from, &me, &amount);

        s.set(&Key::TotalShares, &(total_shares + shares));
        s.set(&Key::TotalAssets, &(total_assets + amount));
        let key = Key::Shares(from);
        let held: i128 = env.storage().persistent().get(&key).unwrap_or(0);
        env.storage().persistent().set(&key, &(held + shares));
        shares
    }

    /// Burn `shares` and pay out their current value. Fails while redemptions
    /// are closed, which is the case the Lockbox has to survive.
    pub fn redeem(env: Env, from: Address, shares: i128) -> i128 {
        from.require_auth();
        let s = env.storage().instance();
        assert!(s.get::<_, bool>(&Key::Open).unwrap(), "redemptions closed");

        let key = Key::Shares(from.clone());
        let held: i128 = env.storage().persistent().get(&key).unwrap_or(0);
        assert!(shares > 0 && shares <= held, "bad share amount");

        let total_shares: i128 = s.get(&Key::TotalShares).unwrap();
        let total_assets: i128 = s.get(&Key::TotalAssets).unwrap();
        let amount = shares * total_assets / total_shares;

        env.storage().persistent().set(&key, &(held - shares));
        s.set(&Key::TotalShares, &(total_shares - shares));
        s.set(&Key::TotalAssets, &(total_assets - amount));
        token(&env).transfer(&env.current_contract_address(), &from, &amount);
        amount
    }

    /// Test hook: the admin pays yield into the vault, lifting the share price.
    pub fn add_yield(env: Env, amount: i128) {
        let s = env.storage().instance();
        let admin: Address = s.get(&Key::Admin).unwrap();
        admin.require_auth();
        token(&env).transfer(&admin, &env.current_contract_address(), &amount);
        let total_assets: i128 = s.get(&Key::TotalAssets).unwrap();
        s.set(&Key::TotalAssets, &(total_assets + amount));
    }

    /// Test hook: open or close the redemption window.
    pub fn set_open(env: Env, open: bool) {
        let s = env.storage().instance();
        s.get::<_, Address>(&Key::Admin).unwrap().require_auth();
        s.set(&Key::Open, &open);
    }
}

fn token(env: &Env) -> token::Client<'_> {
    let addr: Address = env.storage().instance().get(&Key::Token).unwrap();
    token::Client::new(env, &addr)
}
