#!/usr/bin/env bash
# Runs the failure paths of the Lockbox against the contract already deployed
# on Stellar testnet by testnet-demo.sh. The unit tests cover the same paths
# with a mocked clock; here the deadlines pass in real time on a real ledger.
#
# Scenarios:
#   A  shipped, arrival never verified, settle-by passes  -> seller keeps the advance only
#   B  funded and accepted, never shipped, ship-by passes -> buyer refunded in full
#   C  disputed, arbiter stays silent past its deadline   -> agreed default applies
#   D  settled, buyer disputes, arbiter rules             -> arbiter's amount is paid
#   E  bad terms and a withdrawn proposal
#   F  buyer disputes straight after shipment; factors are still posted  -> default applies
#
# Usage: scripts/testnet-scenarios.sh        (LOCKBOX=<id> to target another deployment)
set -euo pipefail
cd "$(dirname "$0")/.."

CFG="$PWD/.testnet-keys"
NET=(--network testnet --config-dir "$CFG")
UNIT=10000000
# Defaults to the contract deployed by the last testnet-demo.sh run.
LOCKBOX=${LOCKBOX:-$(grep -o 'lockbox  C[A-Z0-9]*' testnet-run.log | awk '{print $2}')}
OUT=""; ID=""

say()  { printf '\n== %s\n' "$*"; }
note() { printf '   %s\n' "$*"; }
sha()  { printf '%s' "$1" | shasum -a 256 | cut -d' ' -f1; }
addr() { stellar keys address "$1" --config-dir "$CFG"; }
call() { local src=$1; shift
  stellar contract invoke --id "$LOCKBOX" --source "$src" "${NET[@]}" -- "$@"; }
run()  { # must succeed; prints the contract's events and the tx link
  OUT=$(call "$@" 2>&1) || { echo "$OUT"; exit 1; }
  grep -o 'Event: [A-Z].*' <<<"$OUT" | sed -E 's/^Event: /   event  /; s/"G[A-Z0-9]{52}([A-Z0-9]{4})"/G..\1/g' || true
  local tx; tx=$(grep -o 'explorer/testnet/tx/[0-9a-f]*' <<<"$OUT" | tail -1 | cut -d/ -f4 || true)
  [ -n "$tx" ] && note "tx     https://stellar.expert/explorer/testnet/tx/$tx"
}
errname() { case "$1" in 1) echo NotFound;; 2) echo WrongState;; 3) echo NotApproved;;
  4) echo BadTerms;; 5) echo TooLate;; 6) echo TooEarly;; 7) echo NotVerified;;
  8) echo OutOfBounds;; 9) echo NotParty;; 10) echo VaultShortfall;; *) echo "?";; esac; }
reject() { # reject <expected error name> <source> <fn and args...>: the call must fail that way
  local want=$1; shift
  if OUT=$(call "$@" 2>&1); then echo "   UNEXPECTED: call succeeded"; exit 1; fi
  local code; code=$(grep -m1 -o 'Error(Contract, #[0-9]*)' <<<"$OUT" | grep -o '[0-9]*' || true)
  local got; got=$(errname "${code:-0}")
  [ "$got" = "$want" ] || { echo "   UNEXPECTED: wanted $want, got $got"; echo "$OUT" | tail -5; exit 1; }
  note "rejected: $got"
}
get()   { call buyer get --id "$1" 2>/dev/null; }
state() { get "$1" | grep -o '"state":"[A-Za-z]*"' | cut -d'"' -f4; }
final() { echo "$(get "$1" | grep -o '"final_amount":"[0-9]*"' | grep -o '[0-9]*') / $UNIT" | bc; }
expect_state() { local got; got=$(state "$1")
  [ "$got" = "$2" ] || { echo "   UNEXPECTED: trade $1 is $got, wanted $2"; exit 1; }
  note "state  $got"; }
wait_past() { # wait until the ledger clock is safely past a unix time
  local target=$(( $1 + 12 )) left
  left=$(( target - $(date +%s) )); [ "$left" -gt 0 ] && note "waiting ${left}s for the deadline to pass"
  while [ "$(date +%s)" -lt "$target" ]; do sleep 3; done; }

BUYER=$(addr buyer); SELLER=$(addr seller)
roles() { printf '{"verifier":"%s","tracker":"%s","inspector":"%s","arbiter":"%s"}' \
  "$(addr verifier)" "$(addr tracker)" "$(addr inspector)" "${1:-$(addr arbiter)}"; }
terms() { # terms <ship_by> <settle_by> <dispute_window> <arbiter_window> <use_vault>
  printf '{"cap":"%s","advance_bps":5000,"floor":"%s","default_amount":"%s","ship_by":%s,"settle_by":%s,"dispute_window":%s,"arbiter_window":%s,"use_vault":%s,"terms_hash":"%s"}' \
    $((1000 * UNIT)) $((600 * UNIT)) $((800 * UNIT)) "$1" "$2" "$3" "$4" "$5" "$(sha 'scenario terms')"; }
open_trade() { # open_trade <terms json>: buyer proposes, seller accepts
  run buyer open --buyer "$BUYER" --seller "$SELLER" --roles "$(roles)" --terms "$1"
  ID=$(tail -1 <<<"$OUT"); run seller accept --id "$ID"; note "trade  $ID"; }
payout() { run seller payout --id "$1"; note "paid   [to_seller, to_buyer] = $(tail -1 <<<"$OUT")"; }

say "Target"
note "lockbox $LOCKBOX"
note "trade 1 from the demo run is $(state 1)"

# ---- Start the three trades that have to wait for a deadline ---------------
say "A. Shipped, but arrival is never verified"
NOW=$(date +%s); A_SETTLE=$((NOW + 150))
open_trade "$(terms $((NOW + 90)) $A_SETTLE 0 60 false)"; A=$ID
run verifier ship --id "$A" --doc_hash "$(sha 'booking A')"
note "nobody posts documents or arrival; trying to expire before settle-by:"
reject TooEarly buyer expire --id "$A"

say "B. Funded and accepted, never shipped"
NOW=$(date +%s); B_SHIP=$((NOW + 45))
open_trade "$(terms $B_SHIP $((NOW + 600)) 0 60 false)"; B=$ID
reject TooEarly buyer expire --id "$B"

say "C. Disputed in transit, and the arbiter stays silent"
NOW=$(date +%s)
open_trade "$(terms $((NOW + 600)) $((NOW + 1200)) 0 30 true)"; C=$ID
run verifier ship --id "$C" --doc_hash "$(sha 'booking C')"
run verifier confirm_documents --id "$C" --doc_hash "$(sha 'B/L C')"
run tracker confirm_arrival --id "$C" --evidence "$(sha 'discharged C')"
run seller dispute --id "$C" --by "$SELLER" --reason "$(sha 'buyer will not agree a grade')"
C_DEADLINE=$(( $(date +%s) + 30 ))
reject TooEarly seller expire --id "$C"

say "F. Buyer disputes straight after shipment, before any factor is in"
NOW=$(date +%s)
open_trade "$(terms $((NOW + 600)) $((NOW + 1200)) 0 60 false)"; F=$ID
run verifier ship --id "$F" --doc_hash "$(sha 'booking F')"
run buyer dispute --id "$F" --by "$BUYER" --reason "$(sha 'pre-emptive')"
F_DEADLINE=$(( $(date +%s) + 60 ))
note "the verifier and tracker can still post the two factors:"
run verifier confirm_documents --id "$F" --doc_hash "$(sha 'B/L F')"
run tracker confirm_arrival --id "$F" --evidence "$(sha 'discharged F')"

# ---- While those deadlines run: a dispute the arbiter does resolve ----------
say "D. Settled at 950, buyer disputes, arbiter rules 700"
NOW=$(date +%s)
open_trade "$(terms $((NOW + 600)) $((NOW + 1200)) 600 600 false)"; D=$ID
run verifier ship --id "$D" --doc_hash "$(sha 'booking D')"
run verifier confirm_documents --id "$D" --doc_hash "$(sha 'B/L D')"
run tracker confirm_arrival --id "$D" --evidence "$(sha 'discharged D')"
run inspector settle --id "$D" --final_amount $((950 * UNIT)) --evidence "$(sha 'survey D')"
note "payout inside the dispute window:"
reject TooEarly seller payout --id "$D"
note "a stranger (the tracker's account) tries to dispute:"
reject NotParty tracker dispute --id "$D" --by "$(addr tracker)" --reason "$(sha 'x')"
run buyer dispute --id "$D" --by "$BUYER" --reason "$(sha 'half the pallets were soft')"
note "payout while disputed:"
reject WrongState seller payout --id "$D"
note "arbiter tries to rule below the advance already paid:"
reject OutOfBounds arbiter resolve --id "$D" --final_amount $((499 * UNIT))
run arbiter resolve --id "$D" --final_amount $((700 * UNIT))
payout "$D"
expect_state "$D" Paid

say "E. Bad terms, and a proposal withdrawn before acceptance"
NOW=$(date +%s); T=$(terms $((NOW + 600)) $((NOW + 1200)) 0 60 false)
note "buyer names itself arbiter:"
reject BadTerms buyer open --buyer "$BUYER" --seller "$SELLER" --roles "$(roles "$BUYER")" --terms "$T"
run buyer open --buyer "$BUYER" --seller "$SELLER" --roles "$(roles)" --terms "$T"
E=$(tail -1 <<<"$OUT"); note "trade  $E (proposed, not accepted)"
note "verifier tries to ship an unaccepted trade:"
reject WrongState verifier ship --id "$E" --doc_hash "$(sha 'booking E')"
run buyer cancel --id "$E"
expect_state "$E" Refunded
note "seller tries to accept after the buyer withdrew:"
reject WrongState seller accept --id "$E"

# ---- Come back to the deadlines ---------------------------------------------
say "B. Ship-by has passed: anyone can refund the buyer"
wait_past "$B_SHIP"
run tracker expire --id "$B"
expect_state "$B" Refunded
note "verifier tries to ship after the refund:"
reject WrongState verifier ship --id "$B" --doc_hash "$(sha 'booking B')"

say "C. The arbiter's deadline has passed: the agreed default applies"
wait_past "$C_DEADLINE"
run buyer expire --id "$C"
note "final  $(final "$C") (arrival was verified, so the default of 800)"
payout "$C"
expect_state "$C" Paid

say "A. Settle-by has passed with no verified arrival"
wait_past "$A_SETTLE"
run buyer expire --id "$A"
note "final  $(final "$A") (the advance only, not the default of 800)"
payout "$A"
expect_state "$A" Paid

say "F. The arbiter's deadline has passed on the early dispute"
wait_past "$F_DEADLINE"
run seller expire --id "$F"
note "final  $(final "$F") (arrival is on record, so the default of 800, not the advance)"
payout "$F"
expect_state "$F" Paid

say "All scenarios behaved as expected"
note "https://stellar.expert/explorer/testnet/contract/$LOCKBOX"
