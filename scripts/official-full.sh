#!/usr/bin/env bash
# Enumerate every upstream server test file and delegate runs by class.
# Bash only. This script never runs tests itself: --run-a/--run-b/--run-c
# exec the respective delegate scripts (scripts/upstream-{a,b,c}.sh).
#
# Embedded list refreshed 2026-12-27 from upstream v2.6.7; v2.7.0 keeps the same 75 server test files
#   ls /tmp/opencode/upstream/packages/server/test/*.test.ts   (75 files)
# Historical v2.5.1 derivation (69 files) and classification counts in the
# comments below are kept for context; new v2.6.7 rows are marked NOT-RUN
# where the upstream bun runner is not wired, with their Rust test port noted.
# Classification per docs/official-classification.md (A=18, B=2, C=49)
# refreshed by docs/r10-cclass.md (C Yes/Partial/No post-shim runnability)
# and docs/r11-structural.md (media Partial->Yes*, usage Partial*).
# artifact/session-shell/voice moved to C-partial upstream-c after r16/r17
# verified passes (1/1, 2/2, 1/1); remote-access joined upstream-c in r19
# after the v15 trust-peer forwarder + native session tokens (3/3);
# provider joined upstream-c in r21 via the shim pending-plugin registry (1/1);
# r48 moved the pending-window provider filtering/404 into Rust via seam;
# r48 moved the worktree plugin engine from the Bun shim into Rust plugin_host;
# r48 moved generate/usage/schema-error service outcomes behind Rust env-gated seams;
# r48 moved the video fake-provider leg behind a Rust video_override seam (probe bytes at boot);
# r48 moved voice (boot probe) and job (per-request snapshot) behind Rust seams;
# r48 moved session-diff fake-execution turns behind a Rust per-prompt seam; session-shell reclassified (env translation only);
# r48 moved vcs SdkPlugins provider outcomes behind a Rust per-request seam;
# r48 forwards zero-override createEmbeddedRoutes (rpc-handler-errors) to Rust + RPC outcome seam;
# r48 serves client-mcp from Rust via shim WS bridge + client_mcp_tools/call seams (no TS graph);
# r48 owns remoteAccessDenied (ServerProcess leg) via Rust denied-message seam probe;
# r49 serves flag-channel from Rust via exact-shape embedded gate + stored_state seam;
# r49 serves session-instances from Rust via Instance-selector transport + outcome seams;
# r50 owns service-status + handler-policy via env-gated Rust seams (SUT-file shims, default-off);
# r51 owns auth (sync curl seam) + defect-response (dedicated spawn + SQL seam + log bridge);
# r51 owns request-tracing via verify seam + gated TS tracer proxy in process.ts;
# r52 owns persistent-pty-handoff via per-instance Rust seam decisions (sync transport);
# r52 serves fetch-option via reverse embedder-fetch bridge (gate invert, token loopback);
# r54 serves machine-iroh via gated Testing capture + endpoint injection (real QUIC to Rust);
# rpc-handler-errors (r23), machine-workspace-routes (r24), client-mcp (r26),
# schema-error (r27) and session-admit-location (r30) joined upstream-c;
# persistent-pty joined upstream-a in r26 (7/7 gated);
# process joined upstream-a in r41 (r33 4/4 gated; T2 pairing + T4 raw
# Rust-served, T1 transform + T3 remoteURLs vacuous TS-boot);
# machine-routes joined upstream-a in r46 via the process-shim dedicated
# spawn + real WS link (7/7 Rust-served; Rust file read range/symlink fixes).
#
# Runner assignment (actual delegate FILES lists, not class alone):
#   A files -> upstream-a        (18 A + persistent-pty/process/machine-routes (C files, r26/r41/r46); upstream-a.sh also runs `model`)
#   B files -> upstream-b        (pty-transport, space)
#   C-runner twenty-seven -> upstream-c (artifact, auth, client-mcp, codemode-api, defect-response, fetch-option, flag-channel, handler-policy, job, machine-iroh, machine-workspace-routes, persistent-pty-handoff, pty-socket, pty-socket.property, provider,
#                                 remote-access, rpc-handler-errors, schema-error, service-status, session-admit-location, session-instances, session-shell, vcs,
#                                 video-generate, voice, worktree)
#   other runnable C in upstream-b.sh FILES -> upstream-b
#     (fetch, flag, model = r10 Yes; fs, generate, media, request-site,
#      session-diff, usage = r10 Partial; integration-policy now forwards
#      to Rust via createRoutes r46; cors remains vacuous TS evidence)
#   remaining C -> NOT-RUN       (7 files, structural reason per row)
# `model` is in both upstream-a.sh and upstream-b.sh FILES lists, so
# runner mentions total 70 for 69 files (62 unique runnable + 7 NOT-RUN; 23+13+27+7).
#
# Usage:
#   scripts/official-full.sh                    print table/counts, run nothing
#   scripts/official-full.sh --run-a [args]     exec upstream-a.sh [args]
#   scripts/official-full.sh --run-b [args]     exec upstream-b.sh [args]
#   scripts/official-full.sh --run-c [args]     exec upstream-c.sh [args]
#   scripts/official-full.sh --check            embedded list vs upstream dir
#   scripts/official-full.sh -h | --help        this help (exit 0)
#
# All args after --run-a/--run-b/--run-c are forwarded verbatim to the
# delegate (file filters, --build, --help, ...); the delegate validates
# filters and exits 2 on --help/unknown files before starting anything.
# Modes are mutually exclusive. Unknown args exit 2.
#
# Env:
#   UPSTREAM_DIR       upstream checkout root for --check
#                      (default /tmp/opencode/upstream). The test dir is
#                      $UPSTREAM_DIR/packages/server/test; for robustness
#                      $UPSTREAM_DIR/test and $UPSTREAM_DIR itself (when
#                      it directly holds *.test.ts) are also accepted.
#   (delegate env such as RUST_TEST_PORT, OPENCODE_RUST_BIN,
#    UPSTREAM_SERVER_DIR is inherited unchanged by the delegate.)
#
# Exit codes: 0 = table printed / --check match / delegate success;
# 1 = --check mismatch; 2 = usage/setup error (incl. --check with no
# upstream test dir present). Delegate exit codes pass through via exec.
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
UPSTREAM_DIR="${UPSTREAM_DIR:-/tmp/opencode/upstream}"

# One row per upstream test file, alphabetical: file|class|runner|reason
# Reason = short structural/blocker note (docs/official-classification.md
# harness column, refined by docs/r10-cclass.md / r11-structural.md for C).
ROWS=(
	"artifact.test.ts|C|upstream-c|r48 Rust-served end to end: Rust plugin_host s3 provider + routes, env-gated transform seam removes provider, Rust PATCH 404 ProviderNotFoundError (1/1)"
	"auth.test.ts|C|upstream-c|r51 Rust-served: env-gated sync ServerAuth shim (curl seam) to Rust pairing ops (4/4)"
	"automation.test.ts|A|upstream-a|Black-box HTTP via ServerFetch/startServer/ServerProcess; no injection (official A)"
	"browser-tunnel.test.ts|C|upstream-a|ServerProcess shim + Rust plugin list/attach RPC/gateway/egress; process-shim config materialization (r42 gated 2/2)"
	"client-mcp.test.ts|C|upstream-c|r48 Rust-served: createRoutes forwarder + shim WS-upgrade bridge (dial-first, close codes verbatim) + client_mcp_tools/call seams + lifecycle fakes; RUST_SHIM_PROCESS=1 per-file (6/6)"
	"codemode-api.test.ts|C|upstream-c|Shim createRoutes HttpRouter forwards to dedicated Rust (r46 1/1); CodeModeApi.fetch reaches Rust main routes directly; /api/codemode/fetch transport parity also tested"
	"config.test.ts|A|upstream-a|Real HTTP via startServer; opencode.json on disk; schema decode assertion-side only"
	"cors.test.ts|C|upstream-b|Direct isAllowedCorsOrigin unit (r10 No); in upstream-b.sh FILES but vacuous TS evidence, Rust not under test"
	"etag.test.ts|C|NOT-RUN|v2.6.7 middleware unit + live HTTP validators; Rust port in tests/official_v267.rs + http_cache unit tests"
	"defect-response.test.ts|C|upstream-c|r51 Rust-served: gated fixture dedicated spawn + fake Database seam (allowlisted SQL on Rust conn) + log bridge (3/3)"
	"event-feed.test.ts|C|NOT-RUN|Permanent: in-process encode counter/throwing encoder/failure instances, no HTTP surface; wire legs active in official_events (encode-once + encoding-failure flipped r53 via seams)"
	"fetch-option.test.ts|C|upstream-c|r52 Rust-served: gate invert (RUST_SHIM_FETCH_OPTION=1) + token loopback embedder-fetch bridge; Rust owns protocol/status (1/1)"
	"fetch.test.ts|C|upstream-b|ServerFetch.make only; shim v5 forwards password/cors/version (r10 Yes, fully black-box)"
	"flag-channel.test.ts|C|upstream-c|r49 Rust-served: exact-shape embedded gate (Global/AI/SessionRunnerModel/Image) + App/Session/Database fakes + stored_state seam; dedicated spawn required (2/2)"
	"flag.test.ts|C|upstream-b|ServerFetch.make + Flag.Overrides string channel translated by shim v5 to OPENCODE_FLAGS (r10 Yes)"
	"fs.test.ts|C|upstream-b|startServer HTTP tests black-box; MCP subprocess spawn-count and bun-process fd-count legs remain (r10 Partial)"
	"generate.test.ts|C|upstream-b|r48 Rust Generate seam: fake Generate config-model outcome reported to Rust; Rust text handler + base-config model (2/2)"
	"handler-policy.test.ts|C|upstream-c|r50 Rust-served: env-gated session-error shim reports to handler_policy seam; Rust owns error bodies/refs (2/2)"
	"heap-dump.test.ts|A|upstream-a|POST /api/debug/heap-dump via ServerFetch.make; Global replace is tmp-root plumbing only"
	"integration-oauth.test.ts|C|NOT-RUN|v2.6.7 OAuth attempt survival; Rust port in tests/official_security.rs"
	"integration-policy.test.ts|C|upstream-b|Shim createRoutes HttpRouter forwards to dedicated Rust (r46 1/1); Rust filters integrations/providers under policies"
	"job.test.ts|C|upstream-c|r48 Rust job_override seam: per-request backgroundJobs snapshot reported by shim; Rust filter/session/error shapes (1/1)"
	"machine-iroh.test.ts|C|upstream-c|r54 Rust-served wire legs: gated Testing capture + listen-head emulation + /proc UDP discovery; TS worker dials Rust endpoint over real QUIC (12/12; pure-unit legs TS-fixture)"
	"machine-link.test.ts|C|NOT-RUN|Permanent (r47, re-assessed r62): TestClock virtual-time legs + TS-object counters (made()/sockets/waits) + direct carrier()/upgrade() pre-Noise legs are structural (no Rust ingress); live wire behavior mirrored in official_experimental (oversized/reconnect/stranger/impostor/embedded legs r62)"
	"machine-routes.test.ts|C|upstream-a|ServerProcess process-shim dedicated spawn + real WS machine link; Rust machine file read range/symlink + ticket/smuggling auth (r46 7/7)"
	"machine-workspace-routes.test.ts|C|upstream-c|Shim fake Workspace.Service.create materializes drivers into Rust workspace registry; tilde/list/broken intercepts (r24 2/2)"
	"mcp-route.test.ts|A|upstream-a|Plain fetch DELETE/POST routing assertions; no MCP server spawned"
	"media.test.ts|C|upstream-b|ServerFetch.make with database.path forwarded; sqlite seeding lands via Rust compat views (r10 Partial, r11 Yes-star)"
	"message.test.ts|A|upstream-a|OpenCode client over ServerFetch.make handler; type-filter/pagination at HTTP boundary"
	"model.test.ts|C|upstream-a, upstream-b|serveRoutes dedicated spawn; pluginsLoaded is boot-wait only; aisdk provider config interpreted by Rust (r10 Yes; in both delegate FILES lists)"
	"options.test.ts|C|NOT-RUN|Permanent (r56): sync Schema.decodeUnknownOption(ServerOptions) unit, no HTTP surface; port/cors/version legs black-box covered (options_schema + port-reject exit-2), fetch-identity leg JS-only by definition; hidden-CLI decode rejected as zero-wire-behavior (r56 assessment)"
	"permission-duplicate-id.test.ts|A|upstream-a|Client/handler HTTP only"
	"permission-saved.test.ts|A|upstream-a|Client/handler HTTP only; Schema assertion-side"
	"persistent-pty-handoff.test.ts|C|upstream-c|r52 Rust-served: env-gated sync seam for begin/cap/reset decisions per instance (11/11)"
	"persistent-pty.test.ts|C|upstream-a|ServerProcess shim forwards pty root/handoff to Rust daemon; attach framing/selection/title parity (r26 7/7 gated)"
	"process.test.ts|C|upstream-a|ServerProcess shim dedicated spawn; T2 pairing + T4 raw ticket smuggling Rust-served, T1 transform + T3 remoteURLs vacuous TS-boot by eligibility design (r33 4/4 gated)"
	"provider.test.ts|C|upstream-c|r48 Rust pending window: env-gated seam from fake SdkPlugins register; Rust /api/provider list omits config provider + 404 get while pending (1/1)"
	"pty-socket.property.test.ts|C|upstream-c|r73 Rust-served: gated handler-replacement adapter relays fake-socket ops to Rust pump seam (ordering/exit taxonomy Rust-owned); 300 fast-check runs PASS"
	"pty-socket.test.ts|C|upstream-c|r73 Rust-served: gated handler-replacement adapter + Rust pump seam (serial deliver/write, first-terminal-wins, detach-once); 4/4 PASS"
	"pty-transport.test.ts|B|upstream-b|Black-box PTY create/token HTTP + real WebSocket connect replay/resize (official B; r10 notes ServerProcess.start path vacuous)"
	"push-routes.test.ts|A|upstream-a|Real HTTP fetch to ServerProcess.start; ECDH client-side key minting only"
	"remote-access.test.ts|C|upstream-c|Rust-served: createRoutes trust-peer headers (legs 1-2) + remote_access_denied seam probe for ServerProcess leg 3, RUST_SHIM_PROCESS=1 per-file (3/3)"
	"request-site.test.ts|C|upstream-b|Test 1 black-box via startServer; test 2 direct RequestSite.rejected unit vacuous (r10 Partial)"
	"request-tracing.test.ts|C|upstream-c|r51 Rust-served: gated withoutParentSpan tracer-wrap verified against Rust W3C seam + process.ts tracer proxy (2/2)"
	"rpc-handler-errors.test.ts|C|upstream-c|r48 Rust rpc_override seam: zero-override embedded forwards to Rust; shim captures ctx.rpc.register and reports per-request outcomes; Rust 500 rpc.internal mapping (2/2)"
	"scratch.test.ts|C|NOT-RUN|v2.6.7 projectless scratch locations/sessions; Rust port in tests/official_session2.rs"
	"server-info.test.ts|C|NOT-RUN|v2.6.7 connectionURLs unit; Rust port in src/server_info.rs unit tests"
	"schema-error.test.ts|C|upstream-c|r48 Rust encoding-failure seam: Rust 500 UnknownError + ref, Rust 400 Payload decode (1/1)"
	"service-status.test.ts|C|upstream-c|r50 Rust-served: env-gated Status.make wrapper reports to service_status seam; Rust SharedServiceStatus transitions (3/3)"
	"session-admit-location.test.ts|C|upstream-c|r48 createEmbeddedRoutes Rust forwarder: Rust synthetic/compact/inbox routes + Session create/inbox HTTP proxies; Location keys read Rust /api/debug/location (1/1)"
	"session-asset.test.ts|C|NOT-RUN|v2.6.7 server-side asset index/events/filters; Rust port in tests/official_events.rs"
	"session-create.test.ts|A|upstream-a|HTTP create/read via ServerFetch handler; schema decode assertion-side"
	"session-delete-interactions.test.ts|A|upstream-a|HTTP via fixture/interactions polling helper; no service injection"
	"session-diff.test.ts|C|upstream-b|r48 Rust session_diff_execution seam: shim wake+capture reported per prompt; Rust canonical turn rows + diff validation (1/1)"
	"session-form.test.ts|A|upstream-a|HTTP form lifecycle via ServerFetch handler"
	"session-import.test.ts|A|upstream-a|Raw handler POST/GET import; Session.Info decode assertion-side"
	"session-instances.test.ts|C|upstream-c|r49 Rust-served: gate (AI+SessionRunnerModel+Instance) + single-compile TS Session transport + outcome seams + per-instance form/permission partitioning (1/1)"
	"session-permission-list.test.ts|C|NOT-RUN|v2.6.7 deleted-location permission list; Rust port in tests/official_v267.rs"
	"session-move-interactions.test.ts|A|upstream-a|HTTP via fixture/interactions polling helper"
	"session-shell.test.ts|C|upstream-c|Rust-served 503s behind shim spawn-env translation (OPENCODE_RUST_NO_EXECUTION_PLANE=1); no shim intercept (2/2)"
	"session-unarchive.test.ts|A|upstream-a|HTTP via ServerFetch handler/client"
	"session-update.test.ts|A|upstream-a|HTTP via ServerFetch handler/client"
	"shell-machine-cwd.test.ts|A|upstream-a|serveRoutes with no overrides; polls shell HTTP endpoints"
	"skill.test.ts|A|upstream-a|Skills on disk + skills config; pluginsLoaded boot-wait only; HTTP list/read"
	"space-store.test.ts|C|NOT-RUN|Permanent: direct SpaceStore via LayerNode.compile over recordedSql bun :memory: DB; Deferred gates/statement counts/raw SpaceRows legs are in-process SUT assertions (r55 assessment); semantics wire/unit-covered (space.test.ts + official space legs)"
	"space.test.ts|B|upstream-b|ServerFetch HTTP plus SSE /api/event framed data chunks across restarts (official B)"
	"sse-failure.test.ts|C|NOT-RUN|Permanent: test-local fake HttpApi + mock HttpClient, no server SUT in path; reserved-failure wire leg flipped r53 via session_log_failure seam, client-propagation leg pending"
	"usage.test.ts|C|upstream-b|r48 Rust UsageLimits seam: injected get() outcome reported to Rust; Rust envelope/null/503 mapping (3/3)"
	"vcs.test.ts|C|upstream-c|r48 Rust vcs_override seam: per-request provider init/base outcomes reported by shim; Rust 501/503/bare-data shapes (6 pass/1 skip)"
	"video-restart.test.ts|C|NOT-RUN|v2.6.7 durable video job restart/output/notice; Rust port in tests/official_events.rs + tests/upstream_video_recovery.rs"
	"video-generate.test.ts|C|upstream-c|r48 Rust video_override seam: shim probes fake provider bytes once; Rust job/blob lifecycle, restart reads, Range/ETag (2/2)"
	"voice.test.ts|C|upstream-c|r48 Rust voice_override seam: boot-probed fake Voice outcomes; Rust bare-data shapes + error mapping (1/1)"
	"workerd-machine-link.test.ts|C|NOT-RUN|Permanent (r47, re-assessed r66): JS-object WebSocketPair SUT + throwing-object legs structural; Rust pair emulation exists in src/workerd.rs but unwired in binary link path, cold-boot resume crypto-structural (snow keys); CR/BB mirrors labeled in r66"
	"workerd.test.ts|C|NOT-RUN|Permanent (r47, re-assessed r66/r79): direct ~24-service replacement graph + TestClock legs structural; binary workerd profile boot/gates BB-covered (workerd_profile.rs + boot wire leg r66), bundled models snapshot/no idle scheduler/plugin-update/pty shapes r79, idle-alarm CR mirror"
	"worktree.test.ts|C|upstream-c|r48 Rust plugin-host worktree engine: plugin strategy setup/create/remove/list, delegate setup create, Rust inventory merge; upstream-c 6/6"
)

err() { printf 'official-full: %s\n' "$*" >&2; }

usage() {
	printf 'usage: %s [--run-a|--run-b|--run-c [args] | --check | -h|--help]\n' "$0"
	printf '  (no args)      print classification table/counts for all 69 embedded files; runs nothing\n'
	printf '  --run-a [args] exec scripts/upstream-a.sh [args] (args forwarded verbatim; delegate validates filters)\n'
	printf '  --run-b [args] exec scripts/upstream-b.sh [args] (args forwarded verbatim; delegate validates filters)\n'
	printf '  --run-c [args] exec scripts/upstream-c.sh [args] (args forwarded verbatim; delegate validates filters)\n'
	printf '  --check        verify embedded list matches upstream test dir if present\n'
	printf '  -h, --help     this help (exit 0; delegate --help via --run-a/--run-b/--run-c exits 2 per delegate convention)\n'
	printf 'env: UPSTREAM_DIR (default /tmp/opencode/upstream) for --check; delegate env inherited unchanged\n'
	printf 'mapping: A -> upstream-a, B -> upstream-b, C-runner twenty-seven (artifact, auth, client-mcp, codemode-api, defect-response, fetch-option, flag-channel, handler-policy, job, machine-iroh, machine-workspace-routes, persistent-pty-handoff, pty-socket, pty-socket.property,\n'
	printf '         provider, remote-access, rpc-handler-errors, schema-error, session-admit-location, session-shell, vcs, video-generate, voice, worktree) -> upstream-c,\n'
	printf '         other runnable C in upstream-b.sh FILES -> upstream-b, remaining C -> NOT-RUN structural\n'
	printf 'exit: 0 ok, 1 --check mismatch, 2 usage/setup; --run-* exit codes are the delegate'\''s (via exec)\n'
}

# --- argument parsing ---------------------------------------------------------
MODE=""
FORWARD=()
for arg in "$@"; do
	case "$arg" in
	--run-a | --run-b | --run-c | --check)
		if [ -n "$MODE" ]; then
			err "modes are mutually exclusive: $MODE and $arg"
			exit 2
		fi
		MODE="$arg"
		;;
	-h | --help)
		if [ -n "$MODE" ] && [ "$MODE" != "--check" ]; then
			FORWARD+=("$arg")
		elif [ -z "$MODE" ]; then
			usage
			exit 0
		else
			err "--check takes no arguments"
			exit 2
		fi
		;;
	-*)
		if [ -n "$MODE" ] && [ "$MODE" != "--check" ]; then
			FORWARD+=("$arg")
		else
			err "unknown argument: $arg"
			exit 2
		fi
		;;
	*)
		if [ -n "$MODE" ] && [ "$MODE" != "--check" ]; then
			FORWARD+=("$arg")
		else
			err "unexpected positional argument: $arg (positional filters only follow --run-a/--run-b/--run-c)"
			exit 2
		fi
		;;
	esac
done

# --- default mode: classification table/counts, no runs -----------------------
print_table() {
	local row file class runner reason
	local n_a=0 n_b=0 n_c=0 n_arun=0 n_brun=0 n_crun=0 n_notrun=0
	for row in "${ROWS[@]}"; do
		IFS='|' read -r file class runner reason <<<"$row"
		case "$class" in
		A) n_a=$((n_a + 1)) ;;
		B) n_b=$((n_b + 1)) ;;
		C) n_c=$((n_c + 1)) ;;
		esac
		case "$runner" in
		*upstream-a*) n_arun=$((n_arun + 1)) ;;
		esac
		case "$runner" in
		*upstream-b*) n_brun=$((n_brun + 1)) ;;
		esac
		case "$runner" in
		*upstream-c*) n_crun=$((n_crun + 1)) ;;
		esac
		case "$runner" in
		NOT-RUN) n_notrun=$((n_notrun + 1)) ;;
		esac
	done
	local total=$((n_a + n_b + n_c))
	local runnable=$((total - n_notrun))

	printf 'official-full: upstream server tests (embedded list, no tests run)\n'
	printf 'sources: docs/official-classification.md + docs/r10-cclass.md (+ r11-structural.md;\n'
	printf '         artifact/session-shell/voice reclassified by r16/r17 upstream-c passes;\n'
	printf '         remote-access added by r19 v15 trust-peer + native session parity;\n'
	printf '         provider added r21 shim pending-plugin registry, upstream-c 1/1;\n'
	printf '         rpc r23, workspace r24, client-mcp r26, schema-error r27, admit r30 upstream-c;\n'
	printf '         persistent-pty r26 upstream-a; process r41 upstream-a gated 4/4, 2 legs vacuous TS-boot;\n'
	printf '         machine-routes r46 upstream-a 7/7 Rust-served; createRoutes forwarder r46 Rust-serves\n'
	printf '         integration-policy/codemode-api/remote-access/provider)\n'
	printf 'list: derived from /tmp/opencode/upstream/packages/server/test/*.test.ts at script-author time (%s embedded)\n' "$total"
	printf '\n'
	printf '## Counts\n'
	printf '\n'
	printf '| Class | Count | Runner |\n'
	printf '|---|---:|---|\n'
	printf '| A | %s | upstream-a |\n' "$n_a"
	printf '| B | %s | upstream-b |\n' "$n_b"
	printf '| C | %s | upstream-b %s C files, upstream-c %s, NOT-RUN %s; see notes |\n' \
		"$n_c" "$((n_brun - n_b))" "$n_crun" "$n_notrun"
	printf '| **Total** | **%s** | runnable unique %s; NOT-RUN structural %s |\n' "$total" "$runnable" "$n_notrun"
	printf '\n'
	printf 'Runner mentions: upstream-a %s files, upstream-b %s files, upstream-c %s files, NOT-RUN %s files.\n' \
		"$n_arun" "$n_brun" "$n_crun" "$n_notrun"
	printf 'Note: model.test.ts is in both upstream-a.sh and upstream-b.sh FILES (counted in both mentions);\n'
	printf '      C-runner twenty-seven artifact/auth/client-mcp/codemode-api/defect-response/fetch-option/flag-channel/handler-policy/job/machine-iroh/machine-workspace-routes/persistent-pty-handoff/pty-socket/pty-socket.property/provider/remote-access/request-tracing/rpc-handler-errors/schema-error/service-status/session-admit-location/session-instances/session-shell/vcs/\n'
	printf '      video-generate/voice/worktree -> upstream-c; remaining C -> NOT-RUN.\n'
	printf '\n'
	printf '## Per-file classification (%s)\n' "$total"
	printf '\n'
	printf '| File | Class | Runner | Reason |\n'
	printf '|---|---|---|---|\n'
	for row in "${ROWS[@]}"; do
		IFS='|' read -r file class runner reason <<<"$row"
		printf '| `%s` | %s | %s | %s |\n' "$file" "$class" "$runner" "$reason"
	done
	printf '\n'
	printf 'NOT-RUN structural: %s C files (see Runner=NOT-RUN rows above); no delegate runs them.\n' "$n_notrun"
	printf 'Run modes: --run-a/--run-b/--run-c delegate to scripts/upstream-{a,b,c}.sh; --check verifies the embedded list.\n'
}

# --- --check mode ---------------------------------------------------------------
do_check() {
	local testdir="" cand
	for cand in "$UPSTREAM_DIR/packages/server/test" "$UPSTREAM_DIR/test" "$UPSTREAM_DIR"; do
		if [ -d "$cand" ]; then
			local probe
			for probe in "$cand"/*.test.ts; do
				if [ -f "$probe" ]; then
					testdir="$cand"
					break
				fi
			done
			[ -n "$testdir" ] && break
		fi
	done
	if [ -z "$testdir" ]; then
		err "upstream test dir not found (UPSTREAM_DIR=$UPSTREAM_DIR; tried $UPSTREAM_DIR/packages/server/test, $UPSTREAM_DIR/test, $UPSTREAM_DIR)"
		err "set UPSTREAM_DIR to the upstream checkout root (or its packages/server dir) and retry"
		exit 2
	fi

	local -A embedded_set=()
	local -A disk_set=()
	local row file rest
	local embedded_count=0 disk_count=0
	for row in "${ROWS[@]}"; do
		IFS='|' read -r file rest <<<"$row"
		embedded_set["$file"]=1
		embedded_count=$((embedded_count + 1))
	done
	local p base
	for p in "$testdir"/*.test.ts; do
		[ -f "$p" ] || continue
		base="$(basename "$p")"
		disk_set["$base"]=1
		disk_count=$((disk_count + 1))
	done

	local missing="" extra="" k
	for k in "${!embedded_set[@]}"; do
		[ -n "${disk_set[$k]:-}" ] || missing="$missing $k"
	done
	for k in "${!disk_set[@]}"; do
		[ -n "${embedded_set[$k]:-}" ] || extra="$extra $k"
	done

	if [ -n "$missing" ] || [ -n "$extra" ] || [ "$embedded_count" != "$disk_count" ]; then
		err "check FAILED: embedded $embedded_count files vs $disk_count on disk in $testdir"
		if [ -n "$missing" ]; then
			err "embedded but missing on disk:$missing"
		fi
		if [ -n "$extra" ]; then
			err "on disk but not embedded:$extra"
		fi
		exit 1
	fi
	printf 'official-full: check OK: embedded %s files match %s (%s on disk)\n' "$embedded_count" "$testdir" "$disk_count"
	exit 0
}

# --- dispatch -------------------------------------------------------------------
case "$MODE" in
"")
	print_table
	exit 0
	;;
--check)
	do_check
	;;
--run-a)
	script="$ROOT/scripts/upstream-a.sh"
	;;
--run-b)
	script="$ROOT/scripts/upstream-b.sh"
	;;
--run-c)
	script="$ROOT/scripts/upstream-c.sh"
	;;
*)
	err "internal error: unhandled mode $MODE"
	exit 2
	;;
esac

if [ ! -f "$script" ]; then
	err "delegate script not found: $script"
	exit 2
fi
err "delegating to $script ${FORWARD[*]:-}"
if [ "${#FORWARD[@]}" -gt 0 ]; then
	exec bash "$script" "${FORWARD[@]}"
else
	exec bash "$script"
fi
