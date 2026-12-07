# missed-aura-slots

Finds collators that miss their Aura slots on the Polkadot and Kusama system chains.

## Build and run

```
# check the last 600 blocks of every chain, then exit
cargo run --release -- --once --back 600

# watch two chains until stopped
cargo run --release -- --chains bridge-hub-polkadot people-kusama
```

| Option                | Meaning                                                              |
| --------------------- | -------------------------------------------------------------------- |
| `--chains <CHAIN>...` | Chains to watch. Default: all. An unknown name lists the known ones. |
| `--back <N>`          | Start N blocks behind the finalized head. Default: 0.                |
| `--once`              | Exit after catching up instead of watching.                          |
| `--poll <SECONDS>`    | Seconds between polls when watching. Default: 6.                     |
| `--db <FILE>`         | Store the findings in this SQLite file and resume from it.           |

Known chains: asset-hub, bridge-hub, collectives, coretime, people and bulletin on Polkadot;
asset-hub, bridge-hub, coretime, people and encointer on Kusama.

## Output

Examples, with the leading timestamp and the `missed_aura_slots:` target left out:

```
WARN missed slot chain="bridge-hub-polkadot" slot=149719537 slot_time="2026-12-07 09:07:24" author="15MV2n..." prev_block=9111620 next_block=9111621
INFO short slot chain="people-kusama" slot=74859871 slot_time="2026-12-07 09:48:24" author="HNrgbu..." blocks=3 expected=4 first_block=11865220 last_block=11865222
INFO summary chain="encointer-kusama" slot_time="2026-12-07 10:28:30" author="G6z6Fm..." missed=20 expected=69 short=0
WARN poll failed chain="people-kusama" error=...
```

## Database

With `--db` every finding is also stored in a SQLite file, which is created if missing:

- `findings`: one row per missed slot, short slot, or gap (a run of missed slots too long to be
  attributed to authors). The columns are described in `src/db.rs`.
- `coverage`: the block ranges that were scanned, per chain. A scanned range without findings had
  none; a range that is not listed was never looked at.

On the next start each chain carries on from where it stopped, so the slots missed while the tool
was not running are found as well. `--back` is then used only for chains that are not in the file
yet. The last 200 blocks are scanned again, so their findings are logged a second time; they are
stored once.

## Reading the results

A finding says that a slot was empty or short. It does not prove that the collator is at fault. The
parachain slot is derived from the relay chain slot, and a block only counts once the relay chain
has included and finalized it, so a finding can also come from:

- the relay chain: a missing relay block, no backing, an availability timeout. Typical signs are the
  same instant missing on several chains of one relay, and short slots of "9 of 12" or "3 of 4"
  blocks, which is one relay slot's worth;
- a cascade: when one block is not included, the blocks built on it are dropped as well and the
  following authors are reported;
- a chain-wide incident, where every author in the gap is reported.

The summary is what to look at. A collator that is offline misses nearly all of its slots, while the
other causes spread over all authors. The tool does not mark these cases itself.

## Known limits

- **A stalled chain is silent.** A finding is logged only when the next block is finalized. If
  finality stalls or the RPC node stops syncing, only the `status` line keeps repeating the same
  numbers.
- **A permanent error blocks a chain.** A block that fails every time (for example state pruned on
  the node for an old block) is retried forever, with `poll failed` each time.
- **Public endpoints are load balancers.** Requests may be answered by different nodes; the tool
  does not check that consecutive blocks are linked by parent hash.
- **No state is kept without `--db`.** Slots missed while the tool is not running are then lost
  unless `--back` covers them.
- **Slot duration is read once at start.** After a runtime upgrade that changes it, `slot_time` is
  wrong until restart.
- **`expected` in the summary is approximate.** It assumes the authority set did not change and can
  be smaller than `missed` on very short ranges.
