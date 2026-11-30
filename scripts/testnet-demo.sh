#!/usr/bin/env bash
# Deploys the Lockbox and the mock vault to Stellar testnet and runs one
# market-priced sea-freight trade end to end (avocados, Mombasa to Algeciras).
#
# The settlement asset is testnet XLM through its Stellar Asset Contract. It
# stands in for USDC: both expose the same token interface and use 7 decimals.
# Because XLM also pays network fees, account balances drift by a few cents.
# The dispute window is set to zero so the run can pay out straight away.
#
# Usage: scripts/testnet-demo.sh
# Needs: stellar-cli 30+, rustup target wasm32v1-none.
set -euo pipefail
cd "$(dirname "$0")/.."

CFG="$PWD/.testnet-keys"   # throwaway testnet keys live here, not in ~/.config
NET=(--network testnet --config-dir "$CFG")
UNIT=10000000              # 7 decimals
OUT=""
TX=""

say() { printf '\n== %s\n' "$*"; }
sha() { printf '%s' "$1" | shasum -a 256 | cut -d' ' -f1; }
addr() { stellar keys address "$1" --config-dir "$CFG"; }
call() { # call <contract> <source> <fn and args...>
  local id=$1 src=$2; shift 2
  stellar contract invoke --id "$id" --source "$src" "${NET[@]}" -- "$@"
}
run() { # like call, but prints only the contract's own events and the tx link
  OUT=$(call "$@" 2>&1) || { echo "$OUT"; exit 1; }
  TX=$(grep -o 'explorer/testnet/tx/[0-9a-f]*' <<<"$OUT" | tail -1 | cut -d/ -f4 || true)
  grep -o 'Event: [A-Z].*' <<<"$OUT" | sed 's/^Event: /   event  /' || true
  [ -n "$TX" ] && echo "   tx     https://stellar.expert/explorer/testnet/tx/$TX"
}
expect_fail() { # the call must be rejected by the contract
  if OUT=$(call "$@" 2>&1); then
    echo "   UNEXPECTED: call succeeded"; exit 1
  fi
  echo "   rejected with $(grep -m1 -o 'Error(Contract, #[0-9]*)' <<<"$OUT")"
}
fee() { # fee <label> <tx hash>: what the network actually charged, in XLM
  local charged
  charged=$(stellar tx fetch fee --hash "$2" "${NET[@]}" 2>/dev/null \
    | grep -o '│ Fee Charged: [0-9]*' | grep -o '[0-9]*$')
  printf '   %-8s %.4f XLM\n' "$1" "$(echo "$charged / $UNIT" | bc -l)"
}
bal() { call "$TOKEN" admin balance --id "$1" 2>/dev/null | tr -d '"'; }
show() { # balances in whole units
  local name id
  for name in buyer seller; do
    printf '   %-8s %10.2f\n' "$name" "$(echo "$(bal "$(addr $name)") / $UNIT" | bc -l)"
  done
  for name in vault lockbox; do
    [ "$name" = vault ] && id=$VAULT || id=$LOCKBOX
    printf '   %-8s %10.2f\n' "$name" "$(echo "$(bal "$id") / $UNIT" | bc -l)"
  done
}

say "Identities (funded by friendbot)"
for name in admin buyer seller verifier tracker inspector arbiter; do
  stellar keys generate "$name" --fund --overwrite "${NET[@]}" >/dev/null 2>&1
  printf '   %-10s %s\n' "$name" "$(addr "$name")"
done

say "Build"
stellar contract build >/dev/null 2>&1
ls -l target/wasm32v1-none/release/*.wasm | awk '{print "   " $5 " bytes  " $9}'

say "Deploy"
TOKEN=$(stellar contract id asset --asset native "${NET[@]}")
VAULT=$(stellar contract deploy --wasm target/wasm32v1-none/release/mock_vault.wasm \
  --source admin "${NET[@]}" 2>/dev/null -- --admin "$(addr admin)" --token "$TOKEN")
LOCKBOX=$(stellar contract deploy --wasm target/wasm32v1-none/release/lockbox.wasm \
  --source admin "${NET[@]}" 2>/dev/null -- --admin "$(addr admin)" --token "$TOKEN" --vault "\"$VAULT\"")
echo "   token    $TOKEN (testnet XLM, standing in for USDC)"
echo "   vault    $VAULT"
echo "   lockbox  $LOCKBOX"

say "Onboard buyer and seller (the walled garden)"
run "$LOCKBOX" admin set_approved --who "$(addr buyer)" --approved true
run "$LOCKBOX" admin set_approved --who "$(addr seller)" --approved true

say "Balances before"
show

NOW=$(date +%s)
ROLES=$(printf '{"verifier":"%s","tracker":"%s","inspector":"%s","arbiter":"%s"}' \
  "$(addr verifier)" "$(addr tracker)" "$(addr inspector)" "$(addr arbiter)")
# Cap 1,000. 50% advance. Floor 600, default 800. Yield on. No dispute window.
TERMS=$(printf '{"cap":"%s","advance_bps":5000,"floor":"%s","default_amount":"%s","ship_by":%s,"settle_by":%s,"dispute_window":0,"arbiter_window":86400,"use_vault":true,"terms_hash":"%s"}' \
  $((1000 * UNIT)) $((600 * UNIT)) $((800 * UNIT)) $((NOW + 3600)) $((NOW + 7200)) \
  "$(sha 'sales contract: Hass avocados, price = market report on arrival')")

say "1. Buyer proposes the trade and locks the cap (1,000)"
run "$LOCKBOX" buyer open --buyer "$(addr buyer)" --seller "$(addr seller)" \
  --roles "$ROLES" --terms "$TERMS"
ID=$(tail -1 <<<"$OUT"); TX_OPEN=$TX
echo "   trade id $ID"

say "2. Verifier tries to ship before the seller has accepted the terms"
expect_fail "$LOCKBOX" verifier ship --id "$ID" --doc_hash "$(sha 'booking MAEU-0412')"

say "3. Seller accepts the terms and the named roles"
run "$LOCKBOX" seller accept --id "$ID"

say "4. Verifier confirms shipment: advance to seller, rest into the vault"
run "$LOCKBOX" verifier ship --id "$ID" --doc_hash "$(sha 'booking MAEU-0412')"
TX_SHIP=$TX
show

say "5. Inspector tries to settle before the two factors are in"
expect_fail "$LOCKBOX" inspector settle --id "$ID" --final_amount $((850 * UNIT)) \
  --evidence "$(sha 'survey report 1')"

say "6. Factor one: bill of lading verified. Factor two: carrier confirms discharge"
run "$LOCKBOX" verifier confirm_documents --id "$ID" --doc_hash "$(sha 'B/L MAEU123456789')"
run "$LOCKBOX" tracker confirm_arrival --id "$ID" --evidence "$(sha 'carrier event: discharged Algeciras')"

say "7. Vault earns six weeks of yield at 4.5% on 500 (2.59)"
run "$VAULT" admin add_yield --amount $((259 * UNIT / 100))

say "8. Inspector tries to post 599, below the agreed floor of 600"
expect_fail "$LOCKBOX" inspector settle --id "$ID" --final_amount $((599 * UNIT)) \
  --evidence "$(sha 'survey report 1')"

say "9. Inspector posts the final amount: 850 of a possible 1,000"
run "$LOCKBOX" inspector settle --id "$ID" --final_amount $((850 * UNIT)) \
  --evidence "$(sha 'survey report 1')"

say "10. Payout (anyone can trigger it; here the seller does)"
run "$LOCKBOX" seller payout --id "$ID"
TX_PAY=$TX
echo "   result [to_seller, to_buyer] = $(tail -1 <<<"$OUT")"

say "Balances after"
show

say "Network fees charged"
fee open "$TX_OPEN"
fee ship "$TX_SHIP"
fee payout "$TX_PAY"

echo
echo "Explorer: https://stellar.expert/explorer/testnet/contract/$LOCKBOX"
