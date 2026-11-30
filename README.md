# Digital Lockbox prototype (Soroban)

A working sketch of the Lockbox on Stellar: one Soroban contract that holds a
buyer's funds, pays the seller an advance at shipment, and settles a final
amount that is only known on arrival.

It was written to check that the design in the accompanying document runs. It
is not a proposal for production code. See "What it leaves out".

## The idea in one paragraph

The buyer locks a **cap**, the most the trade can cost. The seller accepts the
terms and gets an **advance** at shipment. On arrival a named **inspector**
posts the **final amount**, which must fall between a **floor** and the cap.
The seller is paid the final amount; the buyer gets the rest back with any
yield. Fixed-price, quality-adjusted and market-on-arrival trades are the same
flow with different bounds.

## Layout

```
contracts/lockbox        the contract (593 lines with comments) and its tests
contracts/mock-vault     a stand-in yield venue with a share price and a
                         redemption switch
scripts/testnet-demo.sh       deploys both and runs one trade on testnet
scripts/testnet-scenarios.sh  runs the failure paths against that deployment
testnet-run.log               output of the last demo run
testnet-scenarios.log         output of the last scenarios run
```

## Calls

| Call | Signed by | Effect |
| --- | --- | --- |
| `open` | buyer | Locks the cap. Records terms, roles and the sales-contract hash. |
| `accept` | seller | Agrees the terms and the named roles. Nothing moves before this. |
| `cancel` | buyer | Withdraws a proposal the seller has not accepted. |
| `ship` | verifier | Pays the advance. Moves the remainder into the vault if the trade uses it. |
| `confirm_documents` | verifier | Factor one: the transport document checks out. |
| `confirm_arrival` | tracker | Factor two: the shipment arrived. |
| `settle` | inspector | Posts the final amount. Needs both factors and must be within bounds. Starts the dispute window. |
| `dispute` | buyer or seller | Freezes the trade and starts the arbiter's clock. |
| `resolve` | arbiter | Ends a dispute with an amount between the advance and the cap. |
| `expire` | anyone | After a deadline, applies the fallback (below). |
| `payout` | anyone | Redeems from the vault and pays both sides. Retryable. |

Fallbacks when someone goes silent:

| Situation | Outcome |
| --- | --- |
| Not shipped by `ship_by` | Buyer gets the whole cap back. |
| Shipped, both factors in, no price by `settle_by` | The agreed default amount, still open to dispute. |
| Shipped, arrival never verified, `settle_by` passes | Seller keeps the advance only. The balance returns to the buyer. |
| Disputed and the arbiter misses its deadline | Same rule as the two rows above, and final. |

## Tests

```bash
cargo test
```

Eighteen tests, all passing on soroban-sdk 30.0.0:

| Test | What it shows |
| --- | --- |
| `fixed_price_trade_pays_seller_in_full_and_buyer_keeps_the_yield` | Floor = cap reduces the flow to a plain escrow. Yield goes to the buyer. |
| `quality_adjusted_trade_refunds_the_difference_to_the_buyer` | 100k cap settled at 85k: seller 85k, buyer gets 15k back. |
| `inspector_cannot_post_an_amount_outside_the_agreed_bounds` | A wrong or stolen inspector key is limited to the signed range. |
| `settlement_needs_both_verification_factors` | Documents alone, or arrival alone, release nothing. |
| `only_the_named_inspector_can_set_the_price` | The buyer signing the same call is rejected. |
| `nothing_moves_until_the_seller_accepts_the_terms` | The seller agrees terms and roles on-chain, and the buyer can withdraw before that. |
| `roles_must_be_independent_of_each_other_and_of_the_parties` | The two factors need two keys; no party verifies or arbitrates its own trade. |
| `no_shipment_by_the_deadline_returns_everything_to_the_buyer` | Funds cannot be stranded before shipment. |
| `silent_inspector_falls_back_to_the_default_amount` | Funds cannot be stranded after shipment, and the fallback can be disputed. |
| `default_is_not_paid_for_goods_that_never_verifiably_arrived` | No verified arrival, no default: the seller keeps only the advance. |
| `dispute_freezes_the_payout_until_the_arbiter_rules` | No payout inside the window or during a dispute. |
| `dispute_is_rejected_once_the_window_has_closed` | Late disputes and third parties are turned away. |
| `silent_arbiter_cannot_strand_a_disputed_trade` | The arbiter has a deadline too. |
| `an_early_dispute_cannot_keep_the_verification_factors_out` | Documents and arrival can still be posted while a trade is disputed. |
| `closed_vault_delays_the_payout_but_not_the_decision` | If the vault cannot redeem, the settled amount stands and `payout` is retried. |
| `yield_is_a_per_trade_choice` | A short-transit trade can skip the vault. |
| `counterparties_outside_the_walled_garden_cannot_trade` | Allowlist is checked at funding. |
| `terms_that_could_settle_below_the_advance_are_rejected` | Incoherent terms never get funded. |

Two of these are regression tests. The first version paid the default amount
even when arrival had never been verified
(`default_is_not_paid_for_goods_that_never_verifiably_arrived`). A later one let
a party dispute straight after shipment to keep the two factors out, which
turned the fallback into "advance only"
(`an_early_dispute_cannot_keep_the_verification_factors_out`).

## Testnet run

```bash
scripts/testnet-demo.sh
```

Needs `stellar-cli` 30 or later and `rustup target add wasm32v1-none`. The
script creates seven throwaway testnet identities in `.testnet-keys/`, deploys
both contracts and runs a market-priced sea-freight trade: cap 1,000, advance
500, settled at 850, six weeks of yield at 4.5% (2.59).

Last run (27 Nov 2026), from `testnet-run.log`:

- Lockbox: [`CCKPRXZXRP7PBBV2W36OCMXUG43BDSQ4K3HQFGBGEGFPUROZDDSBC57P`](https://stellar.expert/explorer/testnet/contract/CCKPRXZXRP7PBBV2W36OCMXUG43BDSQ4K3HQFGBGEGFPUROZDDSBC57P)
- Mock vault: `CA56C225YUDIJ5DSH5QZQD3QJI35DWQEH23GGCIQBNZEUJY54LK2FADG`
- Seller received 500 at shipment and 350 at payout: 850.
- Buyer received 152.59 back: 150 of unspent cap plus 2.59 of yield.
- Shipping before the seller accepted was rejected (`WrongState`).
- Settling before both factors were posted was rejected (`NotVerified`).
- Settling at 599, one below the floor, was rejected (`OutOfBounds`).
- Fees charged: `open` 0.6090 XLM, `ship` 0.0259, `payout` 0.0017.

Two simplifications in that run. The settlement asset is testnet XLM through
its Stellar Asset Contract, standing in for USDC; both use the same token
interface and 7 decimals. And the dispute window is zero so the script can pay
out at once. XLM also pays fees, so the buyer's closing balance is 9,151.98
where the trade alone would give 9,152.59.

### Failure paths on testnet

```bash
scripts/testnet-scenarios.sh
```

The unit tests cover the failure paths with a mocked clock. This script runs
them against the deployed contract, so the deadlines pass in real time on a
real ledger. Last run (30 Nov 2026), from `testnet-scenarios.log`, trades 2 to
7 on the same contract:

| Scenario | What happened on-chain | Outcome |
| --- | --- | --- |
| A. Shipped, arrival never verified | `expire` before settle-by rejected (`TooEarly`). After it, the trade settled at 500. | Seller kept the 500 advance only. Buyer got 500 back. |
| B. Accepted, never shipped | `expire` before ship-by rejected. After it, a third party triggered the refund. | Buyer refunded 1,000. A later `ship` was rejected. |
| C. Disputed, arbiter silent | `expire` inside the arbiter's 30 seconds rejected. After it, the default applied. | Settled at 800: seller 300 more, buyer 200 back. |
| D. Settled at 950, buyer disputes | Payout inside the window, a dispute by a non-party, payout while disputed and a ruling of 499 were each rejected. The arbiter ruled 700. | Seller 200 more, buyer 300 back. |
| F. Buyer disputes straight after shipment | The verifier and tracker still posted both factors. The arbiter stayed silent past its deadline. | Settled at 800, the default, not at the advance. |
| E. Bad terms and a withdrawal | Buyer naming itself arbiter rejected (`BadTerms`). Shipping an unaccepted trade rejected. Buyer cancelled. | Buyer refunded 1,000. A later `accept` was rejected. |

Every rejection was checked against the specific contract error expected, and
the script stops if any call behaves differently.

## What the prototype taught me

1. **The whole lifecycle fits in one small contract.** The compiled Wasm is
   19.8 KB. No part of the variable-pricing flow needed commodity-specific
   code.
2. **The fallbacks are where the bugs are.** The happy path was right first
   time. Both flaws found so far were in what happens when somebody does not act.
3. **Splitting settle from payout is what lets a slow vault be tolerated.**
   With the mock's redemptions closed, the trade stays `Settled` with the
   amount fixed and the same `payout` call succeeds once they reopen. The mock
   redeems instantly when open, so this does not yet show a request-then-claim
   venue working.
4. **Storage rent is the main on-chain cost, and it is a choice.** 99.8% of
   the `open` fee was in the refundable class that covers storage rent,
   because the contract extends each trade to the network's maximum lifetime
   (about 180 days) on every write. On mainnet a persistent entry already
   lives at least about 120 days, so most trades need no extension at all.
5. **The vault hand-off works as an allowance.** The Lockbox approves the
   vault and the vault pulls, which keeps the interface to two calls. On the
   way back the Lockbox counts the tokens that arrived instead of trusting the
   vault's return value.

## What it leaves out

- **Disputes are free.** Either party can freeze a trade at no cost. Production
  needs a bond or a fee paid by the loser.
- **The inspector can be anyone, including the buyer.** That is deliberate, but
  the controls that make buyer-as-inspector safe are off-chain.
- **Single keys for every role.** Each should be a multisig or a
  policy-controlled contract account.
- **No upgrade path, pause, or per-trade size limit.**
- **One vault, chosen at deploy time, and it is a mock.** It models a moving
  share price and a closed redemption window. It does not model notice
  periods, cut-off times, minimums, or allowlisting of the holder.
- **A vault loss stops the payout** (`VaultShortfall`). There is no way to
  allocate the loss or top the trade up. Who bears it is a product decision.
- **Document hashes are published as events, not kept in contract state.**
  Only the sales-contract hash is stored with the trade.
- **Not audited.** Do not put real funds in it.
