# R23-12 — ledger consistency (docs/scripts check only)

Round 23, subagent 12. **No builds, no test runs.** Owned/changed: this file
(new) plus the plainly-wrong static counts in `scripts/official-full.sh`
(§1, fix stated there). README `OFFICIAL-TESTS` block: not edited (per brief).
Method: `scripts/official-full.sh --check`, parse of the three delegate
`FILES` lists vs `official-full.sh` ROWS, anchored-`#[ignore]` grep over
`tests/official_*.rs`, and grep of `266|275|252|23/23|24/24|212/212|277`
over `README.md` + `docs/*.md` (all hits triaged current-tense vs dated).

## 1. `official-full.sh` vs runner FILES lists — rows correct, static text fixed

`scripts/official-full.sh --check` → `check OK: embedded 69 files match
/tmp/opencode/upstream/packages/server/test (69 on disk)` (exit 0).

Set comparison (runner `FILES` basenames vs ROWS runner column): **exact
match for every runner, no runner file unclassified, no NOT-RUN file in any
runner**:

| Runner | FILES | official-full mentions | Runner-only / official-only |
|---|---:|---:|---|
| upstream-a (`scripts/upstream-a.sh:74`) | 19 | 19 (18 A + `model`) | — / — |
| upstream-b (`scripts/upstream-b.sh:80`) | 13 | 13 (2 B + 11 C incl. `model`) | — / — |
| upstream-c (`scripts/upstream-c.sh:95`) | 10 | 10 (all C, incl. `provider`) | — / — |

Counts: classes A 18 / B 2 / C 49 = 69; unique runnable 41; NOT-RUN 28;
runner mentions 19+13+10+28 = **70** (`model` double-counted in a+b).

**Fix applied here (rows untouched — ROWS were already correct):** the
script's static narrative was plainly wrong vs the runners and has been
corrected in `scripts/official-full.sh`:

- header: “C-runner nine” → ten (list now includes `provider`);
  “remaining C → NOT-RUN (29 files)” → 28;
  “runner mentions total 71” → **70** (69 files + 1 duplicate `model`);
  provenance note now records `provider` joining upstream-c in r21.
- `usage()` mapping and `print_table()` notes: same nine→ten + `provider`
  corrections.

Re-verified after the edit: `bash -n` clean, `--check` still exit 0, printed
counts still A19/B13/C10 mentions, NOT-RUN 28.

## 2. Current-claim numbers (277/11, C 24/24·10 files, routes 212/212)

Ground truth used: 288 `#[test]`/`#[tokio::test]` attrs in
`tests/official_*.rs` minus 11 anchored `^#[ignore` (events 5,
experimental 3, mcp 3) = **277 active / 11 pending**; C runner 10 files /
24 cases (`scripts/upstream-c.sh:95`); routes **212/212** (generated
summary in `docs/route-coverage.md:7`).

Consistent current claims: README:9,49,65,66,69,76,125; `docs/PORTING.md`
Verified-numbers table (:213–217) and :269,316; `docs/UPSTREAM-TESTS.md`
Latest (:34–39) and Round 21-22 update (:273–282).

Stale-number grep outcome:

- `275`, `252`: **no current-tense count claims** in README/current docs —
  only line-number refs (`fetch.test.ts:275`, `pairing.rs:250-252`, …) and
  dated r20 log arithmetic (`docs/r20-ci.md`).
- `266`: only the README CI block (§4, D7) and the correctly dated
  “266/266 at that commit [7aa369e]” (`docs/UPSTREAM-TESTS.md:281`).
- `23/23`: only `docs/r19-harness-restore.md:9` (dated r19 record, D8).
- Genuine stale current-tense claims are D1, D2, D4, D5 below (all
  pre-`provider`/pre-flip leftovers, not in the brief's number list).

## 3. `docs/r19-notrun.md` vs official-full NOT-RUN rows

Set diff: r19 master table (29) − official-full NOT-RUN (28) = **`provider`
only**; official-full − r19 = ∅. Every other r19 file is still NOT-RUN.

`provider` is now runnable: `scripts/upstream-c.sh:99` FILES,
`official-full.sh` ROWS `provider.test.ts|C|upstream-c|… (r21 1/1)`.
Stale r19 lines (the doc is a dated r19 audit; these read as current):

- `:1` title “the 29 remaining NOT-RUN files”; `:6–9` preamble
  (script “still prints 30”, “leaves 29”) — script now computes 28.
- `:22–25` breakdown “29 = 11 + 9 + 3 + 6”, 166 bodies — after removing
  `provider` (createRoutes group, 1 body): 28 = 11 + **8** + 3 + 6, 165 bodies.
- `:30–31` `provider` as bounded shim candidate; `:43–47` named-runtime
  “impossible set” incl. `provider`; `:107` master-table row 17;
  `:148–162` §3.2 group of 9 + the `provider` bullet;
  `:257–281` §4 candidate #2 (also proposes upstream-**b** — actual landing
  was upstream-**c**); `:372` §5 row; `:419–425` §6 (the remote-access fix
  it requests has landed; “provider → upstream-b” did not happen as written).
- Caveat (strict ledger): the pass is shim-assisted (pending-plugin
  registry in Bun; Rust serves the config provider) — r19's “no Rust
  activation phase” point still holds for strict evidence. The stale part
  is the runner-ledger classification, not the strict-evidence caution.
- Still accurate in r19: `schema-error` and `machine-workspace-routes`
  remain NOT-RUN candidates (§4 #1/#3 not yet landed); §6 item 1's count
  instruction is executed (and superseded by the `provider` addition).

## 4. Discrepancy table (ranked)

| Rank | Where | Claim → reality | Severity |
|---|---|---|---|
| D1 | `README.md:126`; `docs/PORTING.md:274–278` and its “re-checked at HEAD” note `:312–314` | “14 structural pending (7 events + 4 experimental + 3 mcp)” → anchored grep = **11 (5 + 3 + 3)**; contradicts the same docs' 277/11 (README:66, PORTING:214). Flipped since: events live-provider trio, experimental artifact leg. | **High** — quoted-number contradiction in both current docs |
| D2 | `docs/UPSTREAM-TESTS.md:95` (`provider` row “Not run”) and `:129` Total row (C 23/23, 9 files, 9/9 list without `provider`) | → C is **24/24, 10 files** incl. `provider` (upstream-c:99; official-full ROWS; doc's own :34–36 and :275–282). | **High** — master-table row contradicts doc's own Latest/update |
| D3 | `scripts/official-full.sh` static text (pre-fix :18,25,27,145,239) | “C-runner nine”, “NOT-RUN (29)”, “mentions total 71” → ten / 28 / **70**. Computed counts and ROWS were always right. **Fixed in this round (§1).** | **High, remediated** |
| D4 | `docs/PORTING.md:239–240` | “C 24/24 … across **9 files**” → 10 files (same section :217, :316). | Medium — internal contradiction, one word |
| D5 | `README.md:122`; `docs/PORTING.md:258` | upstream `provider` listed among items that “remain structural” → runner-ledger stale post-r21 (upstream-c 1/1). Strict-evidence caution (shim pending registry, no Rust activation) remains valid but is unqualified. | Medium (runner vs strict conflation) |
| D6 | `docs/r19-notrun.md` — lines in §3 | `provider` still counted in the 29 NOT-RUN set → 28-set is current; proposed upstream-b landing differs from actual upstream-c. Dated audit, so impact is excerpting risk. | Medium |
| D7 | `README.md:97,117` OFFICIAL-TESTS block: 266/266, 12 pending (events 6, stream 6) | → 277/11 (events 5 pending, stream 7 active). CI-lag block, dated 266-at-`7aa369e` (`docs/UPSTREAM-TESTS.md:281`); **not edited per brief**; README:66 already notes “CI block recomputes next run”. | Low — known lag, excluded by brief |
| D8 | `docs/UPSTREAM-TESTS.md:200–207` (Round 18: C 8 files/20, NOT-RUN 30), `:236–245` (Round 19: 9/23, NOT-RUN 29); `docs/r19-harness-restore.md:9` (C 23/23, 9 files) | Accurate for their dated runs; superseded by Round 21-22 (:273–282) but not labelled superseded in place. | Low — historical, excerpting risk only |

## 5. Bottom line

Runner ledger is fully consistent after the D3 text fix: A19/B13/C10 files,
70 mentions, 41 unique runnable, 28 NOT-RUN, `--check` green. Remaining
actionable doc edits (not owned here): D1 (README:126, PORTING:274–278,
:312–314 → 11 = 5+3+3), D2 (UPSTREAM-TESTS:95,129 → provider PASS, C 24/10),
D4 (PORTING:240 nine→10 files), D5 (qualify `provider` as shim-assisted
runnable, strict-structural). D6–D8 need only supersession notes if touched.
