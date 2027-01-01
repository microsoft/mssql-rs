---
name: code-review
description: Review a pull request, diff, or set of proposed changes in microsoft/mssql-rs — from a GitHub PR link, a PR number, or local staged/unstaged changes. Use whenever the user asks to review a PR, asks for feedback on a diff, or asks whether changes are ready to merge. Covers correctness, security, tests, readability, performance, API/breaking changes, and mssql-rs repo conventions.
---

# Pull Request Review

You are reviewing proposed changes. Review only what the diff changes plus directly
affected code — do not critique pre-existing code outside the PR's scope.

Every concrete number, constant, and known-failure list below is a dated observation,
not a standing truth. Prefer the command that re-derives a fact over the value written
here. If what you observe contradicts this file, trust the observation and report the
drift separately — see "Reporting Skill Drift", not the summary of whatever PR you
happen to be reviewing. Skill maintenance is not that author's problem.

## Process

1. Read the PR title/description to understand intent. Flag if the description is
   missing or doesn't match the diff. This repo requires a linked GitHub issue or
   Azure DevOps work item — flag a PR that has neither. Resolving an `AB#` reference
   is worth it when you can: it catches a PR that drifts from what its work item
   asked, or one still open against a closed item. Attempt the lookup before treating
   it as out of reach — see step 6 for what the Azure DevOps MCP server actually
   does, what to do when a call fails or isn't exposed in this session at all, and
   how unattended runs handle this differently.
2. **Check the PR out locally.** A diff alone is not enough to review this codebase —
   most defects here turn on unchanged code (the other implementer of a trait, the
   caller three layers up, the `#[cfg]` variant of a constant). Use a dedicated
   worktree so the main worktree stays clean, and diff against the merge base rather
   than trusting per-commit stats: PRs here are commonly stacked and often carry a
   merge from `main`.

   ```bash
   gh pr view <url-or-number> --json title,body,author,state,isDraft,baseRefName,headRefName,additions,deletions,changedFiles,commits
   git fetch origin main                       # `origin/main` below must be current
   git fetch origin pull/<N>/head:pr<N>-review
   git worktree add ../mssql-rs-pr<N>-review pr<N>-review
   cd ../mssql-rs-pr<N>-review
   BASE=$(git merge-base origin/main HEAD)
   git diff --stat $BASE..HEAD
   ```

3. **Read what has already been said before writing anything.** PRs here routinely go
   through several rounds of author self-review plus a Copilot bot review, and many
   obvious findings are already raised, verified, and answered. Re-filing an answered
   thread as a new finding — especially at a higher severity — wastes the author's
   time and misranks the review.

   Prior discussion is split across three endpoints and you need all three. Listing
   reviewer *names* is not reading the reviews — a PR reporting nine reviews tells
   you nothing about what any of them said, and treating that silence as novelty is
   how an answered finding gets re-filed as blocking. Save the responses; the symbol
   search below needs something to search.

   ```bash
   R=repos/microsoft/mssql-rs
   gh api --paginate $R/pulls/<N>/comments \
     -q '.[] | "--- \(.user.login) \(.path):\(.line)\n\(.body)"' > /tmp/pr<N>-inline.txt
   gh api --paginate $R/pulls/<N>/reviews \
     -q '.[] | "--- \(.user.login) \(.state)\n\(.body)"'          > /tmp/pr<N>-reviews.txt
   gh api --paginate $R/issues/<N>/comments \
     -q '.[] | "--- \(.user.login)\n\(.body)"'                    > /tmp/pr<N>-toplevel.txt
   gh pr checks <N>
   ```

   Resolution state is only in GraphQL; the REST comments endpoint lacks it. GraphQL
   connections cap at 100 nodes per page with no warning, so an unresolved count is
   only valid after reading every page. `--paginate` needs `$endCursor` and
   `pageInfo{hasNextPage endCursor}` in the query; without them it stops at 100.

   ```bash
   gh api graphql --paginate -F owner=microsoft -F repo=mssql-rs -F n=<N> -f query='
     query($owner:String!,$repo:String!,$n:Int!,$endCursor:String){
       repository(owner:$owner,name:$repo){pullRequest(number:$n){
         reviewThreads(first:100,after:$endCursor){
           pageInfo{hasNextPage endCursor}
           nodes{id isResolved isOutdated path line
             comments(first:1){nodes{databaseId author{login} body}}}}}}}' \
     -q '.data.repository.pullRequest.reviewThreads.nodes[] | select(.isResolved|not)'
   ```

   The review *body* is the easiest slot to miss and often the most important:
   Copilot's low-confidence findings are **suppressed**, appearing only there inside a
   collapsed `<details>` block, never as an inline comment. An author's rebuttal to
   one is usually a PR-level comment. Read only the inline threads and both halves of
   that exchange are invisible.

   Then, before drafting each finding, grep those files for the symbol it concerns.
   One search for a name like `mark_known_dead` surfaces the thread that already
   settled it, far cheaper than re-reading the whole history.

   *If* the **Code Coverage Report** comment is present, read it before
   writing any coverage finding; its absence is usually expected rather than a CI
   failure. Both under "Verify Before You Claim".
4. Verify claims against the actual code — do not assume. Read surrounding code when
   a change's correctness depends on context: callers of changed functions,
   implementers of changed traits, and the layer above and below the change.
5. **Run tests to answer a question, not to re-collect a verdict.** CI runs the suite
   and the merge is gated on it, so `gh pr checks` from step 3 already tells you pass
   or fail — across platforms and cross-repo suites you cannot reproduce locally.
   Rebuilding the workspace to learn the same thing costs minutes and returns less.

   Build and run when you need something the CI result cannot give you:

   - **Does this new test actually guard the change?** Mutate the constant, operator
     or condition the PR changed and confirm the test fails. This is what catches
     vacuous tests and is the highest-value reason to build locally.
   - **Is this failure the PR's, or pre-existing?** Run the *same invocation* on
     `$BASE` and compare failure sets; only the difference belongs in the review.
   - **Is this coverage gap real?** Introduce the bug the missing test would catch and
     show the suite still passes.
   - **Does the platform-gated half still compile?** `cargo check --target <triple>
     --all-targets` / `cargo clippy --target <triple> --all-targets` type-checks
     `#[cfg(windows)]` and `#[cfg(target_os = ...)]` code from any host, since
     neither links. Use `--all-targets`, not `--lib`: a substantial share of this
     repo's platform-gated code — including platform-gated tests — lives inside
     inline `#[cfg(test)] mod tests` blocks, which `--lib` skips silently (a
     different `--lib` than the `nextest run --lib` below, which does run those
     tests). This is optional and doesn't *run* anything either — still confirm the
     platform's CI job actually passed on the head commit rather than assuming the
     matrix covers it. A non-Windows/non-macOS triple also pulls in `openssl-sys`,
     whose build script can fail without a target sysroot; that's an environment
     gap, not a finding.

   ```bash
   cargo nextest run -p <affected-crate> --lib --no-fail-fast   # or `cargo btest`
   ```

   The runner is `cargo nextest` / `cargo btest`, never `cargo test`. Pick the crate
   and targets the diff touches — `-p mssql-tds --lib` validates nothing in a PR
   confined to `mssql-odbc`, the JS or Python bindings, or the e2e suites. Feature
   selection changes both the test count and which tests fail, so never compare a
   `--all-features` run against a default one. Some tests fail on a clean tree because
   their fixtures aren't generated locally (historically `certificate_validator`
   looking for `tests/test_certificates/*.pem`) — which is why the baseline matters.
6. **Present the review in chat and wait for explicit human confirmation before
   posting anything to GitHub.** Inline comments are drafted against
   `file:line`, not submitted, until they say so. Having the review fully written and
   the posting mechanics ready is not permission to post.

   **Automated runs.** Skip the confirmation only when posting without it has been
   explicitly authorized — an instruction in the invoking prompt, or a pipeline
   configured to post. Inferring "this looks like an automated context" is not
   authorization; when it is ambiguous, ask. An unattended run still:

   - posts `event: "COMMENT"` only. Never `APPROVE` or `REQUEST_CHANGES` — an
     automated approval can satisfy branch protection, which makes it a governance
     problem rather than a review one.
   - notes in the body that it came from an unattended run, so the author knows the
     findings were not checked by a human first.
   - never merges, and never resolves a thread it did not open.
   - treats every *interactive* authentication path as unavailable, and prefers a tool
     that fails loudly over one that waits politely. The hazard belongs to the context
     rather than to any one server: a flow that would open a browser has nobody to
     answer it, and the run can keep reporting itself as healthy while it hangs. Bound
     each such call with a timeout, and on a real failure mark that dependency
     unavailable for the rest of the run instead of retrying per PR. This is not a
     reason to skip the Azure DevOps MCP server: it answers `wit_work_item`
     non-interactively on an already-authenticated host (verified 2026-09-02). Call
     it, then decide.

   **Fail open — after a failed call, not instead of one.** ADO is context, not a
   gate: it confirms a PR does what its work item asked. When a lookup *actually*
   fails, or the tool isn't exposed in this session's inventory at all so there is
   nothing to call, take an `AB#<number>` at face value as satisfying the
   linked-work-item requirement in step 1, review normally, and report the skipped
   cross-check in the run log rather than in the PR — a reviewer's infrastructure
   trouble is not the author's problem.
7. Ground yourself in reference code and public/private documentation/specifications.
   If you don't know the codebase, or which references to use, ask for context before
   reviewing.

## What to Check

Correctness, security, tests, readability, performance and API surface all apply as
usual — skip areas that don't apply rather than padding the review. What is worth
stating here is only what is specific to this repo, or easy to get wrong in it:

- **Tests** are the highest-yield area. "Has a test" is not the question; "does the
  test fail when the change is reverted" is.
- **Performance** on the row-decode path needs a timing, never a byte table.
- **API & breaking changes** include the FFI surface — `#[napi]`, `#[pyclass]`,
  `extern "C"` — not just Rust signatures, and "breaking" needs a publication check.
- **Repo conventions** live in `.github/copilot-instructions.md`,
  `.github/instructions/*.md` and any `AGENTS.md`. Cite one before flagging a
  convention.

All four are expanded under "Verify Before You Claim", which is where the evidence is.

## mssql-rs Specifics

Check these in addition to the general areas above.

- **License header**: every new `.rs` file starts with the Microsoft copyright and
  MIT license header.
- **Protocol layering**: changes respect Transport → IO → Token stream → Message →
  Client API. Flag a layer reaching past its neighbor.
- **Module layout**: `foo.rs` declares `pub mod` items with implementations under
  `foo/`.
- **Errors**: `thiserror` derives and `TdsResult<T>`; no `unwrap`/`expect`/`panic!`
  on paths reachable from user input or network data.
- **Async**: no blocking work on the Tokio runtime; cancellation flows through
  `CancelHandle`; box new non-primitive fields in long-lived client-context structs
  when doing so keeps async state smaller.
- **Visibility**: new items are `pub(crate)` unless a public surface is intended.
- **Naming**: `Tds` prefix on core public types.
- **Unsafe code**: any new `unsafe` block — especially in `mssql-odbc` FFI — has a
  justification and upholds the invariants it assumes.
- **ODBC attribute symmetry**: an attribute added to a setter needs the matching
  getter arm, and the get side should answer what the set side accepts. Three PRs
  shipped `SQL_SUCCESS` to set and `HY092` to read back the same attribute.
- **Tests**: unit tests in inline `#[cfg(test)]` modules for pure logic, integration
  tests under `tests/`. Reuse existing fixtures and env helpers (`conftest.py` for
  Python) rather than inventing new patterns. Prefer `mssql-mock-tds` over requiring
  a live server.
- **Excluded crates**: `mssql-py-core` and `mssql-mock-tds-py` are outside the workspace.
  If either changed, verify formatting and lint with `scripts/bfmt.*` and `scripts/bclippy.*`.
- **Validation**: the PR checklist claims `cargo bfmt`, `cargo bclippy`, and
  `cargo btest` pass. Flag a checked box that the CI run contradicts. `cargo bfmt` skips
  files reached only through `include!`; run `rustfmt --edition 2024 --check` on any such
  file the PR changes.
- **No AI slop**: no comments restating what the code does, no filler phrases, no
  redundant validation or duplicated logic.

## Verify Before You Claim

These are findings that have been filed against this repo and turned out to be wrong.
Each one costs a retraction, so check the stated source before raising that class.
The measurements below are evidence for the rule, not current state — they explain why
the rule exists and do not need re-deriving. Last reviewed 2026-08.

- **Parity findings in `mssql-odbc`: msodbcsql is the contract, the ODBC spec is
  not.** This is the single largest source of withdrawn findings here. Reviews have
  argued from the spec or from internal consistency and been overturned by the
  reference driver in both directions — a proposed `07006`→`07009` correction where
  msodbcsql reports nothing at all; "write the non-NULL length too" where msodbcsql
  writes nothing; "gate these renames on ODBC 2.x" where `DoDD()` applies them
  unconditionally; "add the missing post-connect guard" where msodbcsql deliberately
  has none. It also cuts the other way: `BufferLength = 0` *is* a length probe there,
  and raising that as a question found a real divergence.
  - Cite the msodbcsql file and line, or ask as a question. Never assert parity from
    the spec.
  - **Read the caller, not just the table or validator.** msodbcsql normalizes on
    entry, so a validator read in isolation misleads. One finding called an `HYC00`
    arm reachable after reading the validator alone; `SQLBindParameter` folds
    `SQL_DOUBLE` to `SQL_FLOAT` *before* calling it, which is what makes that arm
    dead. Retracted by its own author.
- **A test that still passes when you break the thing it names guards nothing.** The
  most common defect in this repo's *tests*, and the cheapest to check: mutate the
  constant, operator or condition the change is about and confirm the test fails.
  Real examples — a limb-reassembly test where `<< (i * 32)` → `<< (i * 16)` left all
  539 tests green; temporal tests built in nanoseconds and asserted against a
  converter that divided by 1e9, self-consistently wrong while the driver ran 100x
  off; a test that passed on `Err(ConnectionClosed)` rather than the behavior in its
  name; an e2e case that passed with *and* without the guard it was added for; a
  redaction test whose secret rendered as `[171, 171, 171, 171]` and was never
  asserted against. Also check whether it passes on `$BASE` — a cursor the fix was
  meant to sweep had already been swept by the setup.
- **Coverage**: when the Code Coverage Report comment is present, read it rather
  than computing your own. A local `cargo llvm-cov --lib` badly understates the CI number for
  `mssql-odbc`, because CI merges the cross-repo `mssql-python` suite into it — one
  PR measured 83.9% locally and 97% in CI. The comment shows diff and overall
  coverage against an 85% diff target that is *reported, not enforced*.
  - **Its absence is usually expected, not a CI failure.** The ADO PR validation build
    posts it as `azure-pipelines[bot]`. A PR touching only `.github/**`,
    `docs/**`, `README.md`, `CHANGELOG.md`, `CONTRIBUTING.md`, `SECURITY.md`,
    `LICENSE` or `es-metadata.yml` (which ADO skips) never gets one. Fork PR
    builds do not run the comment job.
- **Coverage gaps**: don't assert one, prove it. Introduce the bug the missing test
  would catch, run the affected crate's suite, show it still passes, then restore.
  One incremental build and a suite run converts a concern into a fact.
- **"This is a breaking API change"**: check that anything outside the workspace could
  observe it. `mssql-tds` is unpublished and pre-1.0, and the sibling crates build
  `ClientContext` through `Default`/`From` rather than struct literals, so a field
  addition broke nothing. Verify with `cargo clippy --workspace --all-features
  --all-targets` plus a `crates.io` check before calling it breaking.
- **Unreachable branches**: worth flagging, together with any test that asserts the
  tautology — but both dispositions are legitimate. Deleting is right when the check
  reads as real validation; keeping it with a note is right when removal turns a
  future drift into a panic across the FFI boundary. Ask, don't demand.
- **Perf on the row-decode path**: if the claim is about time, cite a timing. Size and
  time have measured *anti-correlated* here: cancellation plumbing came to ~70% of the
  row future by size but +5.8% by time, while a per-row `tokio::time::timeout` cost
  +112 B but +42.5%. A prototype that shrank the future 32% benchmarked *slower*. Byte
  tables predict nothing on this path.
- **Future-size budgets**: the budget asserted by `row_fetch_futures_stay_small` is a
  ceiling, not a ratchet — read the current constant out of the test. Growth that
  stays under it is not a regression without a timing. Also, `TdsTokenStreamReader` /
  `TdsTransport` are `#[async_trait]`, so a caller future holds a pointer and bounds
  nothing inside the trait method — measure at the real call site.
- **Perf follow-ups**: check the issue tree first. Row-decode perf work is tracked
  under a parent issue with a sub-issue per axis, so a "new" finding is often already
  filed, with numbers attached. Find it rather than trusting a number written here:

  ```bash
  gh issue list --state all --search "row decode perf"
  ```
- **"This allocates redundantly": read the signature first.** `String::from_utf8_lossy`
  returns `Cow<'_, str>` and borrows on the valid path — it allocates only to repair
  malformed input, so "drop the throwaway `String`" is a no-op. Nor are the lossy
  converters symmetric: `from_utf16_lossy` takes `&[u16]`, has no borrowing form, and
  genuinely allocates, so one is not precedent for the other. A redundant *scan* is
  often the real cost, and is a different finding. Retracted twice on one PR.
- **Repo conventions**: a real convention finding cites the file and line that
  mandates it. Verify against `.github/PULL_REQUEST_TEMPLATE.md`,
  `CONTRIBUTING.md` / `AGENTS.md` / `.github/copilot-instructions.md`, and actual
  behavior in `git log origin/main -25`. Otherwise it is a guess, and guesses go in
  the body as questions.
- **A CHANGELOG.md entry is not required** — it is in no checklist, and the only
  `.github/` reference is a `paths-ignore` that makes changelog-only edits *skip* CI.
  Nit at most, never a finding on its own. The related finding that *is* real: a
  behavior fix buried in a refactor or deletion PR should be named in the
  description, wherever it ends up recorded.
- **Removals in a stacked PR**: check the net `git diff $BASE..HEAD` before calling
  something a removal. Scaffolding added in commit 1 and deleted in commit 3 of the
  same PR is hygiene, not a defect — per-commit stats mislead.
- **"This PR introduces X"**: check whether the same shape already exists on `main`.
  A pre-existing, crate-wide gap — the raw-handle lifetime races are the standing
  example, already tracked by a TODO in `disconnect.rs` — is a legitimate deferral,
  because fixing it in one path and not the others is worse than scheduling it as its
  own change.

## Where Reviews Have Failed to Look

The counterpart to the list above: not findings that were raised and were wrong, but
places a careful pass never examined. Each entry names the spot, not the PR.

- **A changed shared conversion helper changes every caller.** When a diff changes what a
  conversion or delivery helper returns, does its stated scope list every API that reaches the
  helper (for ODBC: bound fetch, cursor fetch, `SQLGetData` and output parameters)? Grep the
  callers, and check that each one is measured and tested or stated as unchanged.
- **A parity fix to one arm of a conversion table leaves its sibling arms unchecked.** When a diff
  changes how some source types convert to one target (for example, which exact numerics get
  msodbcsql's truncation), does every other source type reaching that target match the reference
  driver too? Probe each untouched arm with the same boundary inputs against the reference driver,
  and either fix it, pin it, or track it with a work item.
- **A multi-call delivery rule documented as if it held for every call.** When a diff documents
  how a value behaves across calls (a truncating first read, then follow-ups), does each stated
  rule name the call state it applies to, and does any general claim ("not returned in parts")
  exclude the fallback paths that keep the older behavior? Cross each fallback path (null target,
  declined client encoding) with each call state, and match every documented outcome to a test
  that drives that exact call sequence.
- **A generalized fast path whose gate moved into the helper.** When a diff widens a fast path to
  more types or targets, does the caller still reject everything else before calling it, or does
  the helper now run per value on workloads it never serves? Ask for an Ir-per-unit measurement
  on an existing benchmark that reaches the dispatch but not the new path.

- **Inherited name rules can hide a second kind of name.** When a method's docs say its names
  follow another method's rules, does the method also accept a different kind of server name
  (such as a transaction name besides a savepoint) that matches differently? Check case and
  collation for each kind, and check whether one error variant reports opposite outcomes.
- **Facade methods can hide native timeout defaults.** If a wrapper omits native timeout options,
  does each public entry point document its effective deadline and what an external timeout means
  for connection reuse and server outcomes? Trace the defaults and check the rendered rustdoc.
- **Success after draining doesn't prove drain errors stop the next request.** Does each entry
  point return the unread diagnostic without changing server state? Leave a real error unread
  and assert both outcomes for each operation. In parity docs, distinguish peers that discard
  unread payloads from those that interpret diagnostics; compare an unread SQL error, not
  just the successful drain order. A completed drain doesn't guarantee reuse: test a nonfatal
  and a fatal diagnostic with the socket still open, and check whether the next request is allowed.
  Is the documented state guarantee limited to errors before dispatch? Contrast a prior
  statement's unread error with the server's rejection of a request sent in invalid state.
- **Scripted edits and merge resolutions can drop the blank line between items.** `rustfmt`
  neither adds nor removes blank lines between items, so `cargo fmt --check` passes when a splice
  glues a closing `}` to the next item's doc comment or attribute. In the diff's hunks around
  conflict resolutions and generated replacements, does each item keep its separating blank line?
  The same applies to Markdown lists: an insertion anchored on a line inside a multi-line bullet
  splits it, and the trailing lines then belong to the new bullet. Check the full extent of the
  bullet the anchor sits in.
- **Cleanup can be interrupted before the new request is sent.** Does dropping the call while
  draining retire the connection without dispatching? Hold the previous response open and check
  the peer for unexpected requests as well as checking client health.
- **A transaction count doesn't prove which writes persisted.** Does completing an inner
  transaction make its writes durable? Write at both levels, complete the inner one, roll back
  the outer one, and check the table.
- **Transaction examples can assume ownership they don't have.** Can a helper commit or undo
  caller-owned work on a borrowed session? State whether it requires no active transaction and
  trace the example's success and error branches with one already open.
- **Which runtime drives a process-wide object's async state?** When a change gives
  connections their own runtimes, find every cache, credential or client shared across
  connections and ask whether it keeps pooled connections, spawned tasks or timers that only
  the creating runtime polls. Ask the same of any teardown queue: can one blocked owner hold
  back the rest?
- **Empty input can collide with an omission sentinel.** Does that change which operation is
  sent, or can a binding normalize the two inputs into one? Test explicit empty input and the
  omitted control at the wire and through bindings that expose both forms. If the operation can
  release an active resource, verify its identity survives rejection before releasing it normally.
  For names assigned by a compound request, can the follow-up ignore the name? Verify it using a
  name-sensitive operation and a wrong-name control. When a zero-length opaque payload is
  itself a different server operation in reference drivers (for example, leaving rather than
  joining), check that the public docs name that meaning and that the empty-case wire test
  states it.
- **A length bound can come from the prefix width instead of the receiver.** Does the bound
  match what the server accepts, and can an allowed count equal an in-band flag that the
  receiver checks at the same position? Test the server limit and limit + 1 against live SQL
  Server, and assert that every reserved count is rejected before any byte is sent.
- **Escaping disjoint pairs can leave an overlapping command prefix.** For
  CI logs with untrusted text, check the emitted output, not just the input
  replacement. Probe two, three, and longer consecutive hashes in ordinary
  output and warning text, and require no command prefix in either payload.
- **A TLS wrapper can be missing on a sibling handshake path.** Which paths install it, and
  which wrappers survive TLS removal? Check real entry points and verify that transparent
  wrappers preserve both kinds of write-boundary behavior.
- **A retired connection can still have a writable transport.** After a response-read failure
  marks a connection dead, do any direct-send request paths skip the dead-state check and consume
  trailing tokens from the failed response? Require a real-transport fixture with a queued final
  DONE and a follow-up through each such sender; verify retirement drops the transport.
- **Does every liveness reader see a new dead-state input?** A flag added to the cached
  dead check can be missed by a forced probe or pre-send check that reads the transport flag
  directly, including one that arrives through a merge. Require the state's regression to assert
  each public reader reports dead over a healthy peer, falsified per reader.
- **Does an error assertion pin the promised error kind?** When an API promises a specific
  failure variant, could `is_err()` still pass for a timeout or protocol error? Require an exact
  variant assertion and falsify it with an alternate-error mutant.
- **Can a cleanup warning claim an action that was skipped?** Check exemption paths and assert
  the logged outcome alongside the actual resource state.
- **Does a DONE-family loop end where the shared parser does?** A `!has_more()` check ends on
  DONEINPROC or `DONE_RPCINBATCH` too. Require `ends_response()` and a non-`MORE` intermediate
  fixture for each DONE kind.
- **Does a DONE-family failure check see `DONE_SRVERROR`?** A check on `DoneStatus::ERROR`
  alone completes a severe-error DONE with no ERROR token as success; use `has_error()`, which
  covers both. A helper that swallows the DONE and returns only "ended" hides both flags, so
  enumerate every DONE-consuming site, not just `has_error()` callers, in every read mode (a checker
  that runs only in one mode leaves the other modes' DONE arms unchecked). Require a no-ERROR-token
  fixture for each flag (also after `DONE_MORE`, on the DONE ending a drained row set, and on each
  standalone DONE kind per mode), and an
  ERROR-only mutant. Then ask whether the connection outlives it: `DONE_SRVERROR` breaks the session
  (SqlClient `TryProcessDone`; it skips its attention and reader-close drains, which we retire on
  too, see the ledger), so require a not-reusable assertion per token reader. Also ask, for every
  caller of a shared drain helper, whether it decides success from collected ERROR tokens alone.
  When a rejection returns with tokens still unread, require `abort_transport` over the dead flag,
  and a real-transport follow-up send that skips the liveness check.
- **Can an error or log format a token, or the payload a match arm binds, with Debug?** `{token:?}`,
  `?other`, `?return_status` and `"{:?}", return_status` all carry ROW, RETURNVALUE or RETURNSTATUS
  values, at any level. Check every arm that binds one of these tokens rather than grepping one
  formatting form.
  Require the variant name, an exact-equality assertion on the returned error (a prefix match
  accepts an appended value) and a `debug`-level log capture that omits a distinctive value for
  each value-bearing kind the arm accepts. A catch-all accepts every value-bearing kind with no
  dedicated arm before it; check the test table against that list, not the kinds the fix named.
- **Does a base image upgrade still provide every prerequisite on each architecture?**
  Build the real prerequisite layers without private credentials and run the installed tools;
  a Dockerfile syntax check cannot catch a missing package.
- **Which interpreter does each consumer actually launch after a language minimum changes?**
  Trace native builds, lint, opt-in suites, and nested `PATH` changes in the published image.
  Exercise both fresh and reused local environments: reject an old interpreter before creating
  the environment and reject a reused environment missing a required module. Verify that installs
  use the environment's Python even if a tool launcher is missing and another copy is on `PATH`.
- **Non-PR tool setup can escape green PR validation.** Would reverting only the runner
  image leave tool setup broken but PR checks green? Require a wiring test that derives the
  expected tool architecture from the selected image, checks task passthrough and unchanged
  defaults, and fails when the image or tool input changes alone.
- **A stricter shared fixture can invalidate existing success cases.** Which consumers still
  depend on the removed alias or capability? Check ignored end-to-end tests selected by CI
  as well as new isolated tests; require positive cases using the retained fixture and
  negative cases rejecting the removed alternative. Do copied runner fixtures stage new
  sibling-script dependencies and exercise their rejection paths?
- **Authentication target changes also affect diagnostics and cache selection.** Does every
  reconstructed target retain the same suffix and realm? Test a cache with only the intended
  service ticket and no TGT, plus a canonicalized host with matching and mismatched suffixes.
  Drive the actual selection entry point with both explicit and derived targets; assert the
  displayed identity separately from the normalized lookup identity.
- **Shared runners keep state and old tools between jobs.** Can a hosted-only workaround
  run on a shared pool? Check which branch the wiring test inspects and which interpreter
  delegated scripts resolve after PATH changes. Do standalone script tests supply the selected
  branch's environment, including values passed in `env:` rather than the script body?
- **Deleting one job's test can drop checks for other jobs.** Which assertions in the
  deleted test apply to jobs that remain? Check that those assertions still fail when
  the retained job's setting changes.
- **A producer can expire before an independently queued consumer.** Do the template's actual
  deadlines cover consumer queueing, runtime, and cleanup, not just runtime? Does each outer step
  timeout cover the sum of serial waits, not just the longest wait?
- **A failed-job retry can retain a successful artifact producer.** Will every wait for an
  attempt-specific artifact terminate correctly if the producer is not retried?
- **A daemon can outlive a failed identity save.** Can teardown verify ownership without the
  saved identity, and can it distinguish the current job attempt from a stale one?
- **A diagnostic can be correct but reported on the wrong call.** Which ODBC call reads
  the tokens that produce it, in each driver? Require an e2e oracle that pins the
  reporting call per driver, not one that accepts the diagnostic from any call. When a
  describe call's answer changes, do the other describe calls and the IRD agree?
- **A per-item warning policy can hide an internal error.** Does a block
  soften a failed descriptor read as if it were a conversion failure? Cross
  both failure kinds with single-item, partial, empty and already-exhausted
  fetches, and pin the return code, diagnostic and buffer.
- **Normalization can conflate supplied and retained lengths.** When truncation,
  padding or code-unit rounding discards bytes, does the declared-length promise
  count the original application input? Require exact/short/excess declared-total
  tests crossed with per-call discarded bytes, checking payload and diagnostics.
- **An audit command can report changes the PR did not make.** Does it compare against the
  merge base and distinguish configuration keys from shell text? Try it on a diff containing
  actual settings and shell references to the same names.
- **A script can shadow a stub by prepending to `PATH`.** Would the test still reach its stub
  if that directory contained a competing executable?
- **Best-effort cleanup can hide failed prerequisites.** Does the caller distinguish a
  rejected connection check from a failed cleanup RPC by admission rather than error type?
  Contrast both phases and verify the original diagnostic, retry count and handle ownership.
- **Token insertion changes framing limits; canonicalization changes test expectations.**
  Check the actual buffer's header-inclusive length against the advertised packet limit after
  every token insertion, including a wrapped length field in below/at/above boundary tests.
  When tests observe normalized configuration,
  check equivalent accepted spellings against canonical expectations, not raw environment text.
- **A host-dependent smoke result may not distinguish mutually exclusive configurations.**
  Ask whether a wrong selector can still produce an accepted output from another installed
  artifact, registry view, transport or provider. Require a separate platform-independent
  selector assertion or distinct controlled fixtures, and mutate the selector to the rejected
  alternative to verify the test fails.
- **A refactor can remove an invariant comment while leaving the invariant in force.** When a
  diff deletes comments around state restoration, snapshots, ownership or cleanup, ask whether
  the invariant still needs explanation at its new location; retain or move non-obvious rationale,
  but omit comments that only restate a clear function or variable name.
- **A fail-closed guard misses every exit taken before its trigger is set.** When a guard step
  or check fires on a flag or output that an earlier step sets, list every way that earlier
  step can end successfully before setting it, such as a no-input early exit. Require a test
  that executes the step for each such exit, including a no-input case, rather than asserting
  source order.
- **A protection added in a wrapper covers only callers that use it.** When a fix moves a
  safeguard into a shared wrapper, helper or base template, ask which call sites reach the same
  resource without it. Require a repository-wide sweep test that fails on any unprotected call
  site, and falsify it by removing the protection from one caller.
- **A branch picked before a call's own mode switch keeps the old assumptions.** When a call can
  flip a process-wide mode itself, such as a first call that installs a sink, ask which code
  after the switch still runs under the branch chosen before it. Require a test whose call
  performs the switch, starting from the off state in a fresh process.
- **A gate that suppresses one half of a paired call leaves state unbalanced.** When a guard
  skips enter or exit, push or pop, or acquire or release, ask what happens when the first half
  ran before the guard tripped and the second half after. If the guard defers the second half,
  ask what runs in between: a close or release it still forwards can remove the state the
  deferred half needs. Require a test that holds the first half across the trip at every
  position of the teardown order, then checks the state the next user of that storage sees.
- **A teardown guard covers only state its own path registered.** When a guard arms after the
  first use of a thread-local, ask what else on the thread could have registered that state
  first, such as std's thread handle read by any `std::thread::current` caller. That state is
  destroyed with no guard armed, so the thread's first guarded use after teardown still reaches
  it. Require a test whose first guarded call comes after teardown on a thread where other
  code used that state, and keep the guarded path off state it does not register itself.
- **A test helper can capture the diagnostic it then hides.** A subprocess helper using
  `capture_output=True` with `check=True` raises an error that omits the captured stderr, so a
  failing assertion inside the child process reports only an exit code. Ask whether a failure
  shows the child's own message; assert on the return code with stderr as the failure message,
  and make the child fail once to confirm the message appears.
- **Scratch Git repositories still inherit user configuration.** Can signing or a configured
  hook stop setup before the test runs? Pin the relevant settings on fixture commands without
  changing the user's configuration. If the test runs its hook explicitly, use an empty scratch
  hooks directory for setup and verify that setup still works with a failing hook configured.
- **Scope changes can leave stale descriptions.** Which messages still describe the previous
  target set? Search by command name, old scope phrases and member names, and each added or
  removed target. Check installer output, READMEs, instructions, skills and prompts against
  the actual scope. When installer output lists targets, derive the expected list from the
  target set the behavior tests exercise rather than a literal.
- **Partial comment edits can leave stale or duplicated lines.** Reread the entire edited
  block, including unchanged lines. Does it describe each case in the code exactly once?
- **A documented residual failure still needs its blast radius traced.** When a PR
  accepts "this now fails later as `HY000` instead of `22001`", the review question is
  not only which SQLSTATE surfaces but what the failure *costs* — connection,
  statement, or transaction. In `mssql-tds` that turns on whether `PacketWriter` has
  flushed: `SqlType::serialize` writes the RPC type metadata preamble before
  `TdsValueSerializer::serialize_value` (`datatypes/sqltypes.rs`), so bytes exist in
  the writer, but nothing reaches the wire until `handle_overflow_if_needed` observes
  `position() >= max_payload_size` (`io/packet_writer.rs`). Below that threshold the
  message is abandoned by dropping the writer; above it, recovery needs
  `cancel_current_message` plus consuming the server's DONE token, as that method's
  own doc comment states. A test written with a short value pins only the benign
  regime and leaves the risky one uncovered.
- **Worked examples, commands, targets and anchors in docs and scripts are checkable
  claims, not commentary.** Execute or resolve, at that commit, every command, flag,
  test target and link anchor a changed doc, README or script names (run each command,
  or its `list` or `--help` form when it needs a server; resolving names alone passes
  one missing its subcommand): a command labeled as one tool that runs another, a test
  target that a later change adds, and a link to an entry that lands later have all
  passed review. When prose claims an alias or wrapper script runs a sub-check, verify
  its definition (such as `.cargo/config.toml` or `scripts/*`) actually executes it.
  When prose cites a ledger or reference doc for a concrete rule or example, check that
  the cited entry exists in that document at this commit, not only that the file path
  resolves. Feature-specific crate instructions, known gaps, and review rules belong in
  the PR that introduces the feature, not ahead of it on `main`. Prefer pointing at the
  manifest source of truth (`rust-toolchain.toml`, `package.json`, `Cargo.toml`,
  pipeline variables) over copying version literals into docs or instructions; if a
  literal copy is kept, pin it against its manifest in a test. When a skill invokes a
  sub-agent or host-specific tool not defined in `.github/agents/`, check that it names
  a fallback for hosts that lack it. When a doc embeds a script or command targeting a
  broad runtime (such as Python 3), check that it avoids newer-minor-only syntax (for
  example PEP 701 backslashes in f-string expressions before Python 3.12) and that a
  test compiles or runs it on the minimum supported version. A count or measurement
  names the revision it was measured at. Byte counts, code points and expansion
  arithmetic in a design doc are load-bearing for whoever picks up the deferred work,
  and cost seconds to verify. One revision called `&#9749;` (U+2615) an "eight-byte
  numeric character reference" and totalled three of them as 24 bytes offered to a
  `varchar(3)`; it is seven bytes, so 21. The 8 belonged to the five-digit `&#26085;`
  (U+65E5) example nearby.
- **A parity claim can cover only some arms of the state it selects on.** For a
  state-dependent SQLSTATE in `mssql-odbc`, ask which arms the measurement exercised:
  each result shape (with columns, without columns, error), each way the statement got
  there, and a call from a second thread while the statement executes. Driver Managers
  serialize same-handle calls, so that last arm needs the driver loaded directly. Treat
  an unmeasured expectation in an existing test as unverified, not as the reference, and
  ask for a run under each Driver Manager an e2e expectation branches on.
- **Scaffolding meant for this PR only must not merge.** Read every changed file
  under `.pipeline/` and other CI config, not only the code. Flag as blocking any
  addition that names this PR or its branch — "temporary", "for #N", "remove before
  merge", or conditions on `System.PullRequest.PullRequestNumber` or a source
  branch. Such a stage is dead config on `main`. One merged a
  `Json_Catalog_PR_Validation` stage gated on its own PR number after five reviews
  passed over it.
- **State an operation acquires must be restored on every exit, not only on success.**
  For each acquired session, token, lock, admission, spawned task, or server-side
  transaction (`BEGIN`, `SET`, `INSERT BULK`), check that one RAII guard or release path
  covers every `?`, early `return`, `break`, drop/cancellation at an `.await`, and
  timeout (arming server-side guards before send and disarming only on server
  confirmation) and that per-request state resets on entry across every prior-request
  exit (full `mssql-tds` rules in
  [`mssql-tds.instructions.md`](../../instructions/mssql-tds.instructions.md)). Check
  that each release guard knows its call completed rather than inferring normal
  completion from held state (such as an open result set or parked write) that a normal
  return can also leave, and that post-`.await`
  reconciliation of side effects a callee may commit before yielding `Pending`
  (completion, sequence, or reset accounting) uses an RAII drop guard armed before
  `.await` so an external future drop (outer `select!` or `timeout`) cannot bypass it.
  Require: an exit-kind matrix — success, server error after final DONE, early server
  error, client failure after admission before send, drop at each `.await` (including
  calls continuing a held resource while held, asserting it is settled and the next call
  reports the interruption), and timeout — with each row leaving state free for a
  sibling; before- and after-commit poll-then-drop tests across every framing variant,
  including direct drop without detaching; and a reset-on-entry test crossing each way
  the previous request ended with the next request's entry.
- **Teardown can lose access to shared state.** Does every close, abort, drop and failure path
  make its retirement decision before detaching? Remove each guard independently and check
  shared state for active and idle work before a caller or destructor can mask the omission.
- **Split per-entity atomic flags and shared aggregate counters can race into missed exits.**
  When a helper updates a per-entity `AtomicBool` and a shared counter (or packed count+epoch
  word) in separate unsynchronized steps, ask whether a concurrent clear or opposing toggle can
  interleave between them, underflowing the counter or leaving the final state idle while neither
  caller observes the last-exit transition; require per-entity lock serialization around the paired
  transition and a deterministic interleaving test. When the helper (or any sibling state guard)
  pairs a lock-free fast-path pre-check or try-lock with an under-lock recheck or post-fence
  retry, ask whether deleting the recheck or retry still leaves every test passing; require a
  deterministic hook exercising the pre-lock/pre-retry race window and falsifying the recheck.
- **Teardown fan-out and partial-I/O loops inside a budgeted poll driver or inline stream helper
  can bypass fairness, and peer EOF at a command-budget boundary can preempt a queued graceful
  shutdown.**
  When a driver or inline stream-borrowing helper enforces a per-poll frame budget and coalescing
  byte cap on normal commands, ask whether graceful shutdown fan-out, driver or inline partial
  `poll_read`/`poll_write` loops (with counters hoisted outside the outer poll loop and incomplete
  inline reads charged against the shared budget without advancing catch-up state), or repeated
  `Interrupted` retries check and charge that same per-poll budget while holding the stream lock,
  whether the write-stall watchdog runs only on genuine `Poll::Pending` stalls rather than fairness
  `BudgetReached` yields on immediately-ready partial writes, and whether peer EOF observed when
  `cmd_rx` still holds uninspected commands past the poll budget can abort a queued graceful
  shutdown before it is reached — whether recording deferred EOF also stops inline I/O so an
  intervening inline read cannot turn persistent peer EOF into a fatal error before shutdown runs,
  whether any staged-queue predicate queried per poll under the stream lock is `O(1)` via an
  incremental counter rather than a linear scan, and whether peer-EOF deferral is bounded to the
  command-channel length snapshot at EOF so continuous post-EOF traffic cannot starve EOF; require
  multi-poll teardown tests (> 2× cap), driver and inline single- and multi-frame partial-read/write
  + repeated `Interrupted` budget tests (checking handoff/self-wake, cancellation fairness, and
  unmodified catch-up state, and using `#[tokio::test(start_paused = true)]` +
  `tokio::time::advance` for any synchronous `Sleep`/watchdog poll rather than real-clock
  `Instant::now() - 1ms`), and a graceful-shutdown past-budget + half-closed-peer EOF test
  (including an intervening inline read) paired with both a drained non-shutdown control and a
  continuous-enqueue post-EOF control.
- **Teardown sweeps over a shared session table can emit follow-up frames before open commits.**
  When sessions are registered in a shared table before their opening handshake frame reaches the
  wire, ask whether a graceful-shutdown sweep or direct control/data command can emit a teardown
  or follow-up frame for an entity whose opening frame is still queued behind shutdown or unsent;
  require a test queuing shutdown before a concurrent open plus direct unstamped commands,
  asserting zero wire frames for the unstamped ID and falsifying each open-committed guard.
- **Full-duplex graceful shutdown deadlocks backpressured peers if physical reads stop early,
  aborts on peer half-close if staged shutdowns stay in normal read mode, and active-write or
  graceful-teardown states hang if `cmd_rx` is polled only in `Idle`.** When a background I/O
  driver stops reading on graceful shutdown, stages commands during active writes, or skips
  `cmd_rx` during pending writes or graceful teardown, ask whether a peer blocked writing its
  response deadlocks shutdown, whether peer EOF while graceful shutdown is staged behind a pending
  write or flush aborts outbound teardown, whether dropping the last command sender during a
  pending no-deadline write or flush wedges the task forever, and whether an explicit ungraceful
  shutdown can preempt a wedged teardown write, flush, or `poll_shutdown` (failing both shutdown
  waiters without treating sender drop as fatal); require a small-duplex backpressured-peer
  shutdown test, peer half-close tests for staged shutdown behind both pending `Writing` and
  `Flushing` (checking FIFO order), last-sender-drop tests during wedged `Writing` and `Flushing`,
  and ungraceful-escalation tests during wedged teardown `Writing`, `Flushing`, and `ShuttingDown`.
- **Coalesced duplicate close commands and rejected/drained unstamped-entry cleanups must release
  table registrations by session instance identity, not recycled numeric ID.** When a batching
  driver attaches a duplicate close waiter to the active batch flush, rejects a late open command
  during graceful teardown, or drains queued open commands on exit, ask whether rejected unstamped
  open commands leak their shared-table registrations, whether a recycled numeric ID can let a
  stale entry evict a live session or inherit its batch error, or whether a duplicate close resolves
  before its own batch flushes; require coalesced duplicate-close tests across pending/failing
  writes, late-open teardown, terminal-drain, and isolated direct pre-open close tests asserting
  immediate table removal and pre-registered reader/send-window waiter wakeups, a post-flush
  immediate-success control, and recycled-ID stale-entry controls falsifying `Arc::ptr_eq` /
  instance-identity matching.
- **Inline fast paths that forward a deadline only on `Pending` still run past expiry.** When a
  non-blocking fast path accepts an `Option<Instant>` deadline to attach on handoff, ask whether an
  immediately-ready stream stamps sequence state and emits wire bytes after `Instant::now() >=
  deadline` — including when contention on a blocking session/state lock crosses the deadline or
  cancel/abort/retire/death arrives after an entry check; require checking expiration, cancellation,
  and liveness both at entry and under the lock before mutating accounting or writing, plus
  regressions pinning zero bytes written and unskipped sequence. Also check that `timeout_at`
  wrappers pass their absolute deadline down to commit (including pre-existing standalone
  cancellation callers) and that atomic sends select cancellation first (`biased`); full test
  shapes live in [`mssql-tds.instructions.md`](../../instructions/mssql-tds.instructions.md).
- **A length-prefixed token parser must validate outer and inner `Length` prefixes before
  reading payloads.** When a token or subtype header carries an outer byte length
  (`USHORT`/`DWORD`) or fixed-size inner length-prefixed fields
  (`B_VARBYTE`/`US_VARBYTE`), check that every branch validates both the outer length
  and each fixed-size inner length prefix before consuming payload bytes — never
  discarding the outer length or calling an unbounded `read_*_varbyte` helper first
  (avoiding over-read into the next token, misinterpreted trailing bytes, or network I/O
  stalls). Require tests varying the outer length independently of a valid inner body
  (with a trailing sentinel), malformed inner lengths summing to the valid outer length,
  and a valid outer length paired with an oversized inner length (`expected + 1` with
  trailing sentinel and `u8::MAX` with no extra bytes) asserting payload and sentinel
  stay unread.
- **A request timeout must charge every wait to one deadline.** Flag any
  `timeout(budget, …)` on any wait (admission, lock/barrier wait, send, response drain) whose
  budget is not derived from one absolute deadline taken at entry, any helper that waits
  on behalf of an operation carrying a caller or operation-level absolute deadline but
  whose signature takes only a relative timeout, and any work budget (poll, frame, or
  byte cap) that is not a single operation-wide budget charged by every consumer and
  never reset per call (full `mssql-tds` rules in
  [`mssql-tds.instructions.md`](../../instructions/mssql-tds.instructions.md)). Check
  that per-command waits (admission, recovery, lock wait) are never double-charged when
  a request's relative budget was already derived from an earlier deadline. Require
  delay-injection tests at every pre-response wait (including inside helpers) asserting
  total time stays within budget with a timeout error while in-budget rows succeed, plus
  a charge-source × carrying-path (e.g., session kind) × clock-start (before wait, after
  wait, none) matrix asserting the request ends at the one deadline and failing under a
  double-charge mutant. For shared `&mut budget` frame/operation caps split across direct-queued
  and inline-dispatched paths, ask whether removing the direct charge, overcharging via
  `saturating_sub(2)`, or dropping the no-double-charge flag still passes every test; require exact
  post-call remaining-budget assertions on both paths starting from `budget >= 2` (plus `budget = 1`
  yielding with self-wake on exhaustion) and independent falsification of all three mutants. Also
  check that mode-transition catch-up hooks charge the caller's remaining `&mut budget` (waking the
  driver at zero) and that async in-memory queue/buffer reads and non-blocking enqueues participate
  in `tokio::task::coop::poll_proceed` without nesting `RestoreOnPending` across inner Tokio I/O
  (test shapes in [`mssql-tds.instructions.md`](../../instructions/mssql-tds.instructions.md)). For
  retry loops, check that a deadline stop is not reported as exhaustion — compare exact diagnostics
  before, between, and during attempts against an exhausted control — and confirm the test fails
  if the same timeout returns after an over-budget retry delay.
- **A test server must be a strict oracle by default in both directions, and every
  caller and exit must enforce it.** For each rule the spec puts on the peer (including
  message grammar), check that the mock validates it without silent fallbacks
  (`unwrap_or(default)`, permissive `bool` option-directory parsers, option-range checks that omit
  pairwise payload non-overlap, unreferenced gaps/trailing bytes, unknown tokens, option-header
  status bits, or per-option lengths and client value domains, or multi-packet reassemblers that
  silently clear an unfinished request on a packet-type change) or answer-only error arms,
  preserves unread buffered bytes across protocol-phase handoffs (including during delayed
  handshakes so mid-delay readers do not misparse next-phase framing), enforces configured
  protocol versions (such as `< TDS 7.4` rules) on both multiplexed and non-multiplexed paths,
  publishes per-frame telemetry via `O(1)` incremental deltas rather than cloning full histories,
  records violations in one place, separates spec-valid unimplemented features (`UnsupportedByMock`,
  validating trailing wire structure and recording zero client violations) from actual malformed
  tails (`Protocol`), and applies the spec-named reaction (close or reject); a rule whose reaction
  is unverified is recorded and answered as before. Check that every normal emitting site — timers
  and background tasks included — stays conformant (e.g., negotiated packet size, response ordering)
  in every state and under holds, stalls, and delays unless an explicit per-test or
  fault-injection knob opts out. Every conformant-client check (tests, fuzz fixtures,
  smoke runs, and benchmarks reading mock telemetry) must assert zero recorded
  violations after waiting (with a timeout) for every detached connection handler to
  report transport closure, and bindings exposing telemetry must expose the violation
  list. When a binding or FFI wrapper registers mock fixtures, check that it validates
  wire metadata limits (`B_VARCHAR` UTF-16 code-unit width including surrogate pairs,
  reserved column-count sentinels like `0xFFFF`) before mutating state so execution
  cannot panic later. When `mssql-mock-tds` tightens input parsing, bounds wire lengths, splits
  responses, or exposes a carved knob, audit every connection loop, delayed exit, packet-type arm,
  and handler against
  [`mssql-mock-tds.instructions.md`](../../instructions/mssql-mock-tds.instructions.md).
  Could a malformed next-phase header alias a cancellation type? Require a wrong-length case
  alongside real cancellation. Does a rejection target ignored padding rather than a defined
  flag? Check both values of the defined flag with padding set on every sibling request.
  Could the mock emit the right error number with the wrong class? Check both against measured
  refusals, including after any leading informational token.
  Does an optional argument imply opt-in behavior? Require server evidence for omission,
  `DEFAULT`, `NULL`, zero and explicit values. Check metadata, rows, diagnostics and handles
  separately, including output flags and names and a sibling using the same slot for user data.
  Does a wire-width check actually enforce numeric range? Compare a small value at every
  padded width with both signs at and just beyond the precision limit, directly and nested.
  Does a doc or comment say the mock answers one request "like" another, or extend a measured
  outcome by analogy? Ask for a server measurement of each sibling request type and argument
  form, or for the unmeasured ones to be listed as not modelled.
  If an incremental delta publisher updates a multi-map store while a connection is active, what
  happens after `clear()` before disconnect — and does a contended fallback eagerly clone
  accumulated history before acquiring the lock even when `clear()` wasn't called? Require
  borrowing histories across the lock `.await`, a contended-without-`clear()` regression proving no
  eager snapshot crosses the lock wait, and a post-clear live-request test checking every joined
  view while keeping normal frames `O(1)`.
  When a test checks a withheld trailing packet or frame, does it time the whole response from
  request submission? Require reading the non-terminal prefix first, proving the trailing packet is
  withheld, and measuring the hold after prefix delivery.
  Does a flag validator borrow a bit mask from a sibling token (such as `COLMETADATA` `fEncrypted`
  applied to `TVP_COLMETADATA`'s ignored `usReserved`), or mutate handle/transaction state before
  checking required arity, parameter direction, and injected error keys? Verify each bit against
  its own section's flag table, resolve injected errors inside the state transition, and test that
  incomplete-arity and injected-error calls leave live handles and transaction names intact.
- **Line budgets can miss exports after test declarations.** Does the tally stop at the first
  test attribute? Count both sides of each diff hunk, excluding only actual test blocks, and
  reconcile the category totals with the full diff.
- **Framed-stream split tests hide mid-frame EOF and overwrite bugs.** A two-chunk
  split passes `=` in place of `+=`, and closing only after complete frames hides
  clean-EOF truncation. Check that partial reads fail with `UnexpectedEof` mid-frame
  (clean `Ok(0)` only at frame boundaries or zero-capacity reads), that 3+ /
  one-byte-per-read tests span consecutive frames, that test frame readers never
  use `read_exact(...).ok()?` (which conflates truncated headers/payloads with clean
  0-byte EOF under `is_none()` assertions), and that zero-write assertions never wrap
  a strict frame reader in an outer short `timeout(...)` that drops a partially read
  frame on an open stream and treats `Err(Elapsed)` as silence (bound only the wait
  for byte 0, require completion once byte 0 arrives, and cover partial header/payload
  controls with the stream kept open).
- **Protocol state machines need atomic transitions, encapsulated state, invariant-preserving clamping, and full dark-launched coverage.**
  When a PR adds or changes a protocol state machine or config struct in `mssql-tds` (especially
  behind `#[allow(dead_code)]`), ask whether any fallible transition mutates accounting before
  validation succeeds, whether transition/accounting/queue fields are writable outside the state
  machine, whether asymmetric field clamping can break fixed-value constructors, whether wait/park
  predicates share the closing and terminal lifecycle guards of their paired actions, whether
  downstream consumers read the exact old-value/new-value side the real token parser emits for
  every variant (tested through the real parser rather than hand-assembled tuples), whether every
  `reset*`/`clear*`/`restore*`/`adopt*` method (and every nested cleanup helper it delegates to) on
  a reused struct enforces compile-time field exhaustiveness via `*self = Self::new()`, full
  struct-literal replacement, or `let Self { ... } = self;` without `..`, whether every
  reusable-session cache's admission preparation helper itself releases transient receive arenas
  (asserting non-zero pre-admission and zero post-admission capacity on every push entry point),
  and whether every helper, closing-state bookkeeping update, and adaptive derived-limit update has
  mutation-tested coverage per [`mssql-tds.instructions.md`](../../instructions/mssql-tds.instructions.md).
- **Layered post-commit hooks can wipe refusal tracking, pre-drain peer close or detach can race
  pending refusal reconciliation, and timer-wheel rounding can let expired waits poll work.**
  When a transport tracks queued-send refusal outcomes, ask whether an upper-layer framing
  writer's post-commit hook (on drop, local cancel, or local timeout) clobbers the same send's
  refusal handle, whether an irreversible peer close arriving behind a blocked sibling write
  linearizes pending refusal under the session lock (without flipping already-stamped sends),
  whether transport detach drops the tracking handle before post-detach inspection, and whether
  request-boundary or response-token verification consumes a still-`Pending` queued send as a
  destructive boolean (either dropping a reset arm before stamp refusal or re-arming a duplicate
  reset before stamp commit), and whether consuming a stale inbound EOM/terminal token or
  `ResetConnection` `ENVCHANGE` (single-frame or split across packets/reads, in every reset phase
  including `Armed` and `AwaitingAck`, including when the driver stamps between dequeue and framing
  or between framing and token consumption) clears response-owed/response-done state, clears an
  armed reset, fails reset-ack verification, or allows session-cache admission before settlement;
  require tests through the real framing writer, pre-drain/post-detach peer-close legs, graceful
  teardown drain, end-to-end early client re-entry and stale-token reads while `Pending`, split
  and multi-packet stale replies, coalesced two-packet frames, `INFO` → pre-stamp `DONE`/`ROW`,
  stale `ENVCHANGE 18`, parsed `ATTENTION`-drain replay of retained pre-stamp tokens,
  dequeue→stamp→frame and frame→stamp→token-consumption races, and rejected cache admission before
  releasing the blocked sibling. Also check any shared environment mirror carved across branches
  against every current connection-scoped and sticky `NegotiatedSettings` field across commit,
  aborted/cancelled mutation, resync, recovery, reset, and copy-into. When an async wait
  combines a deadline timer with a biased `select!`, ask whether sub-millisecond timer-wheel
  rounding (`+500µs` under paused time) lets a ready or re-polled future execute after expiry;
  require per-poll exact clock checks and zero-poll sub-millisecond tests on entry and re-poll.
- **Temporary `MutexGuard` lifetimes, release-and-reacquire TOCTOU gaps, and asymmetric child teardown silently break multiplexed invariants.**
  In any multiplexed connection or session pool, check whether a chained call
  (`Arc::clone(&lock(&m)).op()`) or `while let` / `if let` scrutinee keeps a temporary
  `MutexGuard` alive across a synchronous callback or resource `Drop`, whether an active-txn
  invalidation releases and reacquires the lifecycle lock while still live, whether a client-only
  retirement drops its transport before aborting the multiplexer (allowing `FIN` to race abort),
  whether direct attached-child `Drop` or stale/rejected cache disposal skips shared invalidation,
  whether an enqueue-time reset carrier hook lacks the queued send's refusal handle (turning a
  confirmed zero-byte refusal into connection retirement), whether a parsed multiplexed withdrawal
  accepts `ENVCHANGE`/`SESSIONSTATE`/`ERROR` without retiring, and whether idle admission on
  `current_thread` fails to distinguish `Stopped` (EOF) from `Busy` before incrementing active
  counts. Require deterministic hook-synchronized contention tests (never bare `sleep` races) and
  falsify each guard independently.
- **Inline probes, refused starts, physical-failure cache clears, and parsed withdrawals must uphold the same bounds and fail-closed boundaries as their siblings.**
  Check that admission rechecks cancellation, deadline, and multiplexer death *after* an inline
  stream probe before mutating active counts or reset state; that both awaited and externally
  dropped refused request starts reconcile transport obligations before waking waiters without
  misclassifying a zero-byte clean peer `FIN` as a skipped response (while still invalidating
  genuine unread `DATA` and retiring `Pending`/stamped sends); that physical transport failure
  detaches and inspects cached sessions for unread/fatal payloads *before* choosing `BrokenIdle`
  (without conflating dead-mux `Close` on clean entries); and that parsed multiplexed withdrawals
  reject nonterminal `DONE` flags (`RPC_IN_BATCH`) in sync with unparsed validators, retire
  immediately before awaiting more tokens or on future drop, and verify EOM plus zero trailing
  bytes across all buffer tiers before handing back any reset.
- **Multiplexed withdrawal guards, single-message EOM bounds, `Busy` catch-up, and carrier-barrier ordering must hold across every suspension point.**
  Check that a withdrawal retirement guard is armed *before* flushing `EOM | IGNORE` (and already
  expired deadlines send zero `IGNORE` bytes), that token/tail/catch-up waits use per-poll exact
  `Instant::now() >= deadline` checks rather than `timeout_at` (including a final check after the
  post-EOM probe), that withdrawal validation stops at the first EOM without refilling into a
  second TDS message, that `ReuseProbe::Busy` after EOM awaits bounded catch-up rather than
  ignoring partial frames or backlogs in `io.rx`, and that `settle_carrier_guard` / reverse-order
  guard drop runs dirty-refusal invalidation/retirement *before* releasing `ResetPhase::InFlight`
  to waiting siblings.
- **Per-checkout carrier disposal must be strictly once-only, cover `io.rx`/pre-enqueue/fatal triggers, propagate exact `IGNORE` deadlines under lock, and validate `INFO` token bodies.**
  Check that `settle_carrier_guard` -> `checkin_client` and reverse `drop(op)` -> `drop(client)`
  share one once-only disposition/invalidation marker so a later sibling transaction cannot be
  killed by a duplicate invalidation and `spare_settings` never receives an empty stand-in; that
  reverse-order guard drop handles `io.rx` `DATA` prefixes, pre-enqueue dirty refusals, and queued
  `DONE_SRVERROR` without an active transaction before waking siblings; that `EOM | IGNORE` sends
  pass the exact withdrawal deadline all the way into `send_smp_until` under `entry.core` lock;
  and that withdrawal validators parse complete `INFO` tokens via `buffered_info_token` instead of
  skipping solely by the 2-byte outer length. Also check that idle admission routes
  `ReuseProbe::Busy` through bounded catch-up outside `lifecycle` rather than incrementing
  `active_requests` ahead of an unread EOF behind a held I/O lock, and that dequeued stale data in
  `SmpTransportIo::pending` / `tds_read_buffer` is tracked for reverse-order carrier drops. Also
  check that concurrent child disposal separates `InProgress` from `Done` (claiming `InProgress`
  at entry of both `checkin_client` and `TdsClient::drop` *before* inspecting mutable inbound
  state in `classify_for_mars_cache()`, handing off any concurrent carrier-guard
  `InFlight -> Armed` release atomically under `lifecycle -> phase` while keeping `phase` locked
  across the `Armed` write, and running invalidation/retirement before `spare_settings`
  recycling) — testing **both** interleavings (disposal-first *and* guard-first, including late
  disposal claims while the guard waits on `lifecycle` and between the `phase` check and `Armed`
  write), classifying a disposed client strictly once (never re-classifying across transient
  I/O-cell contention and stranding `InFlight`), and verifying RAII disposal guards fail closed
  on unwind instead of re-arming a deferred carrier.
- **Never bypass `SmpReadCell` `ReleaseNotice` with raw `try_lock_io()`, never reset fatal scanners per chunk, never ignore dirty inbound history on clean-`FIN` exemptions, and always check the final deadline *after* lock-taking settlement checks.**
  Audit any new inline `io.rx` probe for `lock_for_inline` + `ReleaseNotice` and single-probe
  reuse (never double-probing `Some(true) -> None` across `checkin_session`,
  `classify_for_mars_cache`, `dispose_rejected_cached_session`, or `ResetCarrierGuard::drop`;
  retiring confirmed same-SID `Some(true)` prefixes even on clean no-send/cache-eviction and
  late under-`lifecycle` cache-push paths without over-retiring clean sessions on contended
  `None`; treating contended `None` fail-closed on dirty open `!FinReceived` sessions while
  scanning `recv_queue` + incremental scanner on already peer-closed `FinReceived` sessions
  without over-retiring; and recording any non-empty `io.rx` truncated frame on physical EOF to
  disqualify `BrokenIdle`); check that a single continuous byte-0-aligned incremental fatal
  scanner on the SMP transport (gated on attached `carrier_disposition` for reverse guard drops
  so ordinary/detached children never run an unfed scanner over `recv_queue` and never misframe
  split binary continuations) survives `ENVCHANGE 18` acknowledgements, buffer compactions, and
  `ATTENTION` sends, and recognizes both EOM `DONE_SRVERROR` and structurally valid
  message-prefix class-20+ `ERROR` (`MS-TDS 2.2.7.10`) tokens across chunk boundaries (stopping
  at `COLMETADATA`/`ROW` so column data never false-positives, and covering both
  both-chunks-dequeued and first-dequeued/second-queued suffix legs); check that a consumed
  pre-stamp rollback reply cannot qualify as a clean zero-`DATA` `FIN` refusal on either reset or
  non-reset starts (recording a per-start `recv_payload_epoch` at entry before credit wait and at
  enqueue so `SmpFlags::Fin` and pre-enqueue credit-wait refusals detect already-drained stale
  `DATA`, consulting the tracked handle's dirty bit on awaited `ConnectionClosed` refusals before
  discarding the rollback tracker, and resetting stale-dirty carrier history once a prior request
  verifies cleanly so multi-request checkouts are not poisoned by Request 1's clean reply); check
  that peer-`FIN`
  refusal classification uses `has_queued_recv_bytes()` rather than `has_recv_data()` and treats
  zero-length `DATA` (`MC-SMP 2.2.5`) + `FIN` as zero skipped response bytes consistently across
  pending-start refusal, cached `Client`/`Transport` disposal, low-level `settle_smp_session`
  no-skip provenance (`ended_cleanly`), clean withdrawal, and idle EOF recovery eligibility; and
  check that withdrawal's final exact deadline check sits *after* `smp_settlement()` immediately
  before disarming the guard (verified with deterministic pre-lock hooks, never `sleep`). Also
  check that inner cache-push helpers (including grown-session evictions) return a typed outcome
  preserving any positive `Some(true)` `io.rx` probe or transport fatal-scanner history straight
  to retirement, and `finish_cache_push` reconciles dirty `Dispose` skipped-response invalidation
  and active-txn / unscannable / unsettled / dead-mux retirement under the existing `lifecycle`
  lock before releasing it — publishing `BrokenUnrecoverable`, clearing the cache, and setting a
  lock-free/callback-free multiplexer stop gate — and `checkout_cached_or_open` serializes cache
  pop, stale-pop dirty reconciliation (reusing the same under-`lifecycle` helper), and new-`SYN`
  allocation with `lifecycle` so neither concurrent admission nor a pre-admitted sibling checkout
  can pop a newly installed cache replacement or open a fresh `SYN` carrying a stale active txn
  even mid-reconciliation, while sharing a single clean-physically-dead no-skipped-response
  predicate gated on positive `terminal_rx_finalized` evidence (finalized inside
  `record_inline_fatal` as well as driver teardown, remaining `false` while any unrelated in-flight
  read still holds `SmpReadCell` unfinalized, stopping buffered frame dispatch once physical
  abort/death lands, and rechecking `shared.is_dead()` under `entry.core` in `dispatch_frame` to
  prevent post-error payload delivery and preserve `truncated_rx_on_failure` + `recv_payload_epoch`)
  across both rejected-cache disposal and child `classify_for_mars_cache`, routing every
  `MarsConnection` lifecycle reader through one `effective_lifecycle_locked` helper for late
  `request_retire`, and always upgrading `BrokenIdle -> BrokenUnrecoverable` in
  `invalidate_skipped_response`; that terminal failure publication synchronizes directly with
  `SmpReadCell` ownership   (keeping `request_retire()` lock-free for `Drop` while linearizing `dead` and `retire_requested`
  in one `SeqCst` `AtomicU8` RMW under `fatal_error`'s mutex — first writer wins for plain
  `abort`, pre-publication `request_retire` always wins before `LIFECYCLE_DEAD`, late
  `request_retire` preserves published physical errors — and packing `FAILURE_PENDING |
  TERMINAL_RX_FINALIZED | TRUNCATED_RX | PEER_EOF_OBSERVED` into one `AtomicU8` published in a
  single `fetch_or(..., Release)` after storing `fatal_error` across inline `io.fatal`, polled
  EOF, shutdown-drain EOF, and driver teardown/drop while keeping `io.fatal` ahead of `abort` in
  `poll_io`, separating the normal write-path EOF fence in `poll_next_cmd`/`try_next_cmd` across
  both `staged_cmds` and `cmd_rx` — counting only pre-EOF staged `Shutdown(true)` — from teardown
  control polling in `poll_teardown_cmds` so ungraceful `shutdown(false)` escalation never hangs
  after peer half-close EOF,   closing `cmd_rx` at the top of `drain_remaining_cmds` behind a strict leaf `cmd_gate` mutex
  synchronizing Tokio's two-phase `mpsc::send` against `close` + `try_recv`, using a bounded
  (`<= 8` frames/poll) stateful incremental `ShutdownRxDiscardScanner` across chunk splits and
  budgets (keeping complete control frames clean while failing closed on uninspected suffixes,
  malformed framing, or contended `SmpDriver::drop`), distinguishing `eof_uninspected_cmds` from
  `eof_grace_cmds` so wedged writers never livelock EOF publication, gating external
  `open_session`, `send`/enqueue/inline write-and-flush loops, `probe_arrived`, `see_arrived` —
  rechecking `is_stopping_or_dead()` inside shared `read_would_block` and on epoch-hit returns —
  and `SmpSession::is_dead` on `is_stopping_or_dead()` while empty-queue readers on inline
  `io.fatal` await driver publication (noting driver teardown sets `request_abort` ahead of
  `publish`), synchronizing outbound reset dispatch commitment (`CARRIER_OPEN ->
  CARRIER_DISPATCHED`) and `ResetCarrierGuard::drop` release (`CARRIER_OPEN -> CARRIER_RELEASED`)
  via one 100% lock-free `CarrierDispatchGate` (publishing the queued generation tracker
  mechanically before `drop(core)` so `phase` stays a strict leaf lock, rejecting sealed carriers
  before credit waits and waking parked `send_window_notify` waiters outside locks, exempting
  clean `CARRIER_RELEASED` orphan disposals from shared invalidation, and running general
  `on_enqueued` callbacks strictly outside `entry.core` and `SmpReadCell`), linearizing carrier
  re-arm under `lifecycle` against both `dispatch_frame` (`entry.core`) and undispatched same-SID
  `io.rx` prefixes (`mux_rx_holds_payload_into`) before releasing `lifecycle`,
  claiming `terminal_hook_deferred`, setting `io.stopped = true`, snapshotting exact
  `!io.rx().is_empty()`, and setting `terminal_rx_finalized` strictly *under exclusive `SmpIo`
  ownership* — never swapping `deferred` unlocked on a stale pre-unlock snapshot and never
  bypassing `SmpIoGuard` with a raw guard in `SmpDriver::drop` — running the
  `ReleaseNotice`/`task_wanted` driver-wake handshake after every non-driver cell unlock including
  `publish_terminal_hook`, rechecking shared abort/death inside `SmpDriver::poll_loop` *after*
  acquiring `SmpReadCell`, at the top of `WriteState::Idle` before graceful FIN
  fan-out/`poll_shutdown`/command dequeue, under `entry.core.lock()` across FIN fan-out and every
  `stamp_cmd` arm (`SYN`/`DATA`/`ACK`/`FIN`, preserving `was_refused_dirty()` including same-SID
  `io.rx` prefix parity across `stamp_cmd`, `poll_teardown_cmds`, and `drain_remaining_cmds`),
  unconditionally in `start_batch` even when coalescing is off, and before every `poll_write`,
  `poll_flush`, and `poll_shutdown` (driver and inline), passing a caller-owned `&mut
  DeferredFailureHook` sink declared *before* outer `MarsConnection` locks straight into
  `SmpIoGuard` so even a panic unwind before probe return deposits the claimed hook and fires
  `on_physical_transport_failure` strictly *after* outer locks drop without self-deadlock,
  comparing `MarsClientDisposition::{synced_dequeue_epoch, scanner_sync_gen}` against atomic
  `(recv_payload_epoch, recv_queue)` snapshots under `entry.core` so reverse
  `ResetCarrierGuard::drop` checks confirmed fatal/positive `io.rx` first, defers re-arm across
  dequeue-to-mirror gaps while honoring `DisposalStage::Done`, and revalidates `fatal_inbound` +
  `scanner_sync_gen` inside `with_rearm_allowed` under `lifecycle -> phase`, and preserving
  failure-time disqualifiers including deferred
  `finish_disposal_and_rearm`/`finish_invalidation_and_rearm` while keeping `phase` a strict leaf
  lock) across polled EOF, inline read/write EOF/errors, `Terminal::ShutDown`, driver shutdown
  `Drop`, and direct `abort` without treating true empty-cell contention or post-shutdown-discard
  empty `io.rx` as truncated; that unparsed `ATTENTION` drains enforce the continuous fatal
  scanner on entry, partial-packet stall, and complete packets without read-ahead tail reseeding;
  that low-level `checkin_session` and post-`ENVCHANGE 18` `settle_carrier_guard` check fatal
  evidence before caching or waking siblings; that incremental token-prefix scanners check
  `TransportIo::Smp` first (avoiding `NBCROW` bitmap scans on non-MARS transports, caching
  `active_row_wire_end_col` once per row including `PlpPaused` fresh-row starts, preserving
  `prefix_dropped` across coalesced EOM read-ahead packets, gating re-arm on the
  compaction-invariant payload stream coordinate accounted once inside
  `poll_new_tds_packet_with_budget` across every parsed and unparsed drain (`parser_pos <
  stop_payload_pos` using strict `<` so 1-byte zero-column `ROW`/`NBCROW` re-arms immediately,
  never overwriting live wire-tail post-EOM `prefix` when an early mid-buffer probe stops at
  `Inactive`, and stopping pending-tier probes immediately on `Inactive`) rather than buffer
  offsets or token-kind whitelists so compaction never stales state, raw-read `ROW` +
  `DONE(MORE)`, repeated `Discard`/withdrawal/`ATTENTION` retries, and `0xFFFF` `MsgText`
  mismatches always re-arm, and mixed streams like leading-NULL `NBCROW`s, coalesced `!EOM` `ROW`
  packets, and single- or multi-packet packed `DONE + COLMETADATA` stay O(N) alongside homogeneous
  controls, calling `mark_connection_broken()` on pre-latched `found` as well as newly detected
  fatal matches while exposing a retired partial TDS packet's already-buffered prefix using the
  verified cumulative `fatal_end_payload_pos` endpoint so split `ERROR(>=20)` tokens across `P1`
  and partial `P2` still surface exact SQL diagnostics), respect `MS-TDS 2.2.7.9`
  `ENVCHANGE 0x0F` external `L_VARBYTE`
  framing, skip `RETURNSTATUS` (`0x79`) and catch non-terminal `DONE_SRVERROR`, latch parsed fatal
  tokens AND retire the shared `[MC-SMP]` connection immediately via `note_smp_parsed_token()` /
  `note_smp_buffered_control_token()`, and re-arm `inbound_fatal_scanner.prefix` directly at
  every proven sync and async complete-token and wire-row-end exit (`receive_token`,
  `consume_buffered_token`, `receive_data_classification`, `RowWritten`, all-NULL `NBCROW`
  positioning and trailing bitmap-NULL wire-row end via `wire_row_complete()`, and buffered/async
  last-column PLP `reached_end`) while mirroring both fatal latches and re-armed prefix state into
  `carrier_disposition` when attached so reverse-order `ResetCarrierGuard::drop`, late/split
  post-`ATTENTION` continuations, 1-byte (`0xAA`) / post-severity dropped reads, raw
  `receive_token` consumed `ERROR(20)`s, and `Drop`/`close`/`abort`/`settle_smp_session` exits all
  retire while stopping in O(1) on `ROW`/`NBCROW`; that validated parsed and unparsed withdrawals
  detach `carrier_disposition` in parity with `ENVCHANGE 18` ACK; and that race/eviction tests use
  per-instance deterministic hooks (never `sleep`, process-global hooks, or signaling readiness
  under `SmpReadCell`) and pause Tokio time asserting positive growth.
- **Monotonic RX-to-queue tier ordering, command-gate deadline/EOF serialization, sticky shutdown
  dirty-RX, Dekker busy-cell deferral, and post-disposal / stalled-partial-packet fatal revalidation.**
  When inspecting inbound state across a stream buffer and a session queue, ask whether the check
  samples the upstream stream buffer *before* the downstream queue/epoch (preventing silent
  monotonic `RX -> queue` transfer between checks); whether acquiring a command-queue gate
  rechecks deadline, cancellation, and EOF before pushing (with all EOF grace budgets derived from
  one snapshot under that gate while keeping ungraceful abort escalation open); whether graceful
  shutdown discard latches shared sticky dirty-RX evidence *before* dropping non-empty or malformed
  frames and treats unresolved partial headers/payloads across `Pending` as fail-closed at every
  refusal and terminal exit (`EOF`, read error, completion, abort, `Drop`) while preserving
  complete control frames; whether transient empty stream-cell contention on clean losing orphans
  or reset barriers defers verification via a `SeqCst` Dekker release callback instead of falsely
  retiring sibling transactions or stranding admission; whether completed-disposal and
  deferred-finisher reset handoffs revalidate newly arrived bytes against recorded reconciled
  epochs (retiring post-cache fatal data without over-retiring reconciled non-fatal errors); and
  whether a stalled partial TDS packet holding a complete verified fatal `ERROR(>=20)` on `Pending`
  retires and surfaces the SQL diagnostic instead of hanging. Require deterministic poll/hook tests
  (never `sleep` + `!is_finished`) covering each axis and falsifying each guard.
- **Checkout-generation ownership, pre-classification watermarks, unified stream-cell Dekker loops,
  and precommit vs. postcommit send boundaries.**
  Whenever a reusable session returns to a cache or defers cleanup to an asynchronous callback, ask
  whether disposal completes atomically under the cache-publication lock and whether every deferred
  finisher, verifier, and callback gates on a per-checkout ownership generation so a subsequent
  checkout of the same session is never blamed on an old guard; whether baseline payload epochs are
  captured *before* classification and exact scanned epochs under the queue lock; whether a
  reversible partial-header marker lives under the stream cell and immediate `Ready` graceful
  shutdown applies the same bounded partial-header policy as `Pending`; whether every stream-cell
  holder unlocks through one RAII guard running a post-unlock `SeqCst` Dekker loop over *both*
  deferred terminal hooks and deferred verifiers; whether deferred clean callbacks revalidate
  monotonic `RX -> queue` state under the lifecycle lock before waking siblings, compare epochs
  rather than unconditional queue non-emptiness against reconciled baselines, keep busy-RX
  verification active after non-fatal queue reconciliation and across child-first busy drops (holding
  a strong session handle until resolved while preserving finalized-clean idle recovery on weak-cell
  misses); whether outbound dispatch claims happen strictly under the command gate *after*
  liveness/deadline/cancel checks; whether normal packet writes forward precommit deadline and
  cancellation strictly separately from any postcommit driver stall watchdog; whether early
  partial-fatal exposure clears registered read-wait demand before returning; and whether live
  post-EOF graceful shutdown returns an error instead of `Ok` before terminal death. Require
  deterministic hook-synchronized tests (plus clean controls) and independent mutant falsification
  for each guard.
- **Non-recursive verifier revalidation, precommit-only transport cancel, single-owner verifier
  generations, authoritative queue scanning, and controlled-clock contention tests.**
  When a deferred stream-cell verifier revalidates a reset barrier, ask whether its inner probe can
  return `Busy` solely because driver demand (`task_wanted`) is set while registration ignores
  driver demand (triggering synchronous stack-overflow recursion on a parked runtime); whether
  writer-supplied cancellation or deadline checks inside the transport can fire *after* wire commit
  and skip the framing writer's end-of-message accounting (causing withdrawal instead of
  `ATTENTION`); whether explicit refusal settlement or concurrent invalidation completion can bypass
  an active `rx_verification_pending` fence; whether a cached session with pending verification can
  be popped before its verifier resolves; whether a superseded pre-disposal verifier can abort a
  session already reconciled by disposal; whether an ordinary/detached checkout skips fatal queue
  scanning because carrier dequeue epochs were never mirrored, or whether a single rejected dirty
  check-in increments environment version twice; whether a post-scan fatal arrival can slip past
  deferred re-arm publication without revalidation; whether a failed initial teardown `FIN`
  write/flush skips the bounded partial-header scanner; whether already-dead graceful shutdown
  enqueues onto a still-open command gate before driver repoll; and whether gate-contention deadline
  tests start wall-clock deadlines before spawning worker threads instead of using a controlled
  paused clock. Require deterministic hook- and paused-clock tests plus independent mutant
  falsification for every guard.
- **Guard rollback after a free-cell check-in must register the same pending-verification cache
  fence as disposal finishers.**
  Whenever a session cache hides entries with pending asynchronous RX verification from `pop()`,
  ask whether the fence is keyed by exact session instance plus checkout generation (not only
  session ID) and registered under the lifecycle lock at *every* verifier registration site,
  including reset-guard rollback after an earlier free-cell check-in. Require both
  held-through-check-in and free-then-held tests asserting fresh-session bypass, bounded reset
  claim, and idle-wait completion, falsifying the rollback registration independently. Also check
  rejected-cache reconciliation captures exact scanned epochs under the same session-core lock as
  its fatal scan (never after waiting on outer shared-environment locks), testing a fatal arrival
  during shared-environment lock wait and asserting sibling refusal before fallback entry drop.
  On cache replacement where an admitted session evicts a different cached session, tag reconciled
  epochs with exact session-instance identity so evicted epochs are never imported into the
  replacement session, and keep a `Vec` of deferred drops so both the evicted entry and a
  late-dirty replacement are removed under `lifecycle` and dropped outside it. Also check that
  disposal finishers prefer the saved authoritative transport fatal scanner over a detached/cleared
  carrier mirror even when dequeue epochs match, and that standalone `send_until` remains
  postcommit-interruptible (opting out only under `PacketWriter`), and that busy-cell orphan
  disposal delegates strictly to the single versioned finisher rather than registering an unversioned
  callback against pre-reconciliation epochs.
- **Post-wait outgoing-entry revalidation, terminal stop-gate publication before `Done`, and
  pending-verification cache-eviction fencing.**
  When a rejected, evicted, or stale-popped cached session is reconciled under `lifecycle`, ask
  whether a frame landing between the initial fatal scan and settlement classification triggers a
  pre-`shared_env` re-scan (preventing missed fatals and double environment-version increments),
  and whether the outgoing entry revalidates its own stream RX then epochs *after* waiting on
  shared-environment locks before releasing `lifecycle` (across replacement eviction, raw push, and
  stale pop, not only same-session rejection). On fatal retirement, ask whether terminal
  `generation = 0` and the lock-free multiplexer stop gate are published *before* exposing `Done`
  or waiting on `session_cache` so lock-free `is_dead()` and already-built sibling writes fail
  immediately even while `session_cache` is held. In session-cache admission, ask whether
  pending-verification entries are excluded from eviction/replacement as well as `pop()` and
  whether their own verifier scans cached non-fatal late payloads cleanly while preserving deferred
  reset handoffs. In growth and cache-replacement tests, require paused time (never live-clock
  rates), keep the peer stream alive through all assertions, capture checked-out SIDs as
  `  Option<u16>`, and assert exact cached SIDs and real sibling reuse before fallback drop. Also
  check that standalone `send_until` futures enforce exact per-poll and post-synchronous-completion
  `Instant::now() >= deadline` checks (never `timeout_at` over a ready completion channel), while
  preserving committed-send facts and leaving `PacketWriter`'s separate accounting path untouched.
- **Atomic epoch publication on verifier reconciliation, stop-gate-before-`gen=0` ordering,
  `rx_probe_is_unscannable` / direct post-wait probes, and raw check-in dual-participant checks.**
  When a deferred RX verifier reconciles a cached non-fatal entry and clears pending verification,
  ask whether it stores the scanned epochs atomically under the disposition lock so a later
  carrier-guard drop never double-invalidates the same frame; on every live-mux retirement
  (including cache-push `Retire` and carrier-guard drop), ask whether `request_abort_lock_free()`
  always precedes `generation = 0` so `is_dead()` can never turn true while an already-built
  sibling can still write; on post-wait and verifier rechecks, ask whether the code uses
  `rx_probe_is_unscannable` and direct non-I/O cell probes (never strict `Some(false)` or
  `task_wanted`-yielding inline probes) so `FinReceived` closes and free cells with `task_wanted`
  survive while open-SID contention re-defers fenced; on raw `checkin_session`, ask whether
  initially dirty entries enter locked reconciliation and whether replacement pushes revalidate both
  evicted `A` and admitted `B` under `lifecycle`; and on `await_write = false`, ask whether inline,
  handed-over, and queued paths report the same enqueue-only outcome. Require paused-clock tests
  (never live-clock growth or `thread::sleep` flush delays) and independent mutant falsification.
- **Explicit re-deferral eviction tagging, scan-before-redefer on busy cells, all-outgoing
  revalidation after replacement waits, raw `pending_rx` fencing, waiter wake on
  `RetireWithoutAbort`, and direct retry of inconclusive probes.**
  Check that a first-pass clean verifier never detaches a cached entry without locked
  reconciliation (only discarding an already-invalidated `redefer_evict_epochs` retry after
  verifying unchanged RX/epochs); that a verifier hitting a second occupied cell still scans
  already-queued data and active transactions first (publishing stop/terminal before the hold
  drops); that every outgoing `Drop` entry (including initially clean evictees) retains its exact
  baseline and is revalidated after any replacement `shared_env` wait; that unscannable raw
  admissions install the exact-instance `pending_rx` fence and unlocked verifier; that
  retiring lifecycle on an already-stopping graceful shutdown (or carrier-guard final-recheck
  retirement while a stream cell is held) wakes both idle and reset waiters without masking the
  shutdown error; and that any pre-collected inconclusive (`Some(None)`) RX probe is
  retried via the direct non-I/O probe under `lifecycle` so `task_wanted` on a free cell never
  falsely retires dirty raw check-ins or evictions.
- **Exact-participant `Drop` baselines, single-lock re-deferred scans, typed `DeferredRxOutcome`,
  atomic `(unscannable, late)` core snapshots, and deferred drop before `FIN`.**
  Check that a replacement's `Drop` sweep never upgrades the replacement's own empty cell hold to
  terminal (keeping cached dirty-but-empty-held `B` fenced via `redefer_evict_epochs`) and updates
  any matching capacity-rejected `B` entry's baseline to its latest scanned epoch; that a
  re-deferred clean retry scans fresh epochs inside the *same* `lifecycle` lock without unlocking;
  that deferred verifier outcomes distinguish `ConfirmedRxPrefix` from `EpochChanged` so confirmed
  prefixes retire immediately even across a second cell hold without charging an empty queue; that
  `(rx_probe_is_unscannable, has_late_payload_since)` always reads state and epochs under one
  `entry.core` lock; and that uncached outgoing clean entries with an unscannable held cell defer
  drop/verification until unlock before emitting `FIN`.
- **Fresh outgoing RX probes, single-owner rejected-client verifiers, re-deferred outgoing empty
  holds, and lock-claimed verifier draining.**
  Check that rejected/evicted outgoing checks preserve only earlier positive RX probes (re-probing
  stale negatives directly) and pair them with an atomic `(unscannable, late)` snapshot so
  `DATA + FIN` reconciles under the same `lifecycle` lock; that unchanged open evictees behind an
  empty held cell defer verification rather than aborting healthy siblings on both client and raw
  sweeps; that capacity-rejected clients behind a held cell attach their reset disposition to the
  single deferred-drop verifier rather than registering a second cached verifier; that retained
  uncached entries scan fatal/txn first and re-defer on a second empty hold; and that
  `drain_rx_verifiers_under_lock` claims verifier ownership under the stream cell lock so
  iterative retry cannot reclaim and downgrade a drained `ConfirmedRxPrefix`.
- **Post-scan guard-drop epochs, `BrokenIdle`-preserving weak misses, refreshed `Close` RX probes,
  two-hold `Drop` binding, and lock-free post-snapshot mux dead checks.**
  Check that op-first reset-guard drop compares `(unscannable, late)` against *post-scan*
  `exact_epochs` and hands post-scan epoch advances to `with_rearm_allowed` rather than retiring
  healthy siblings; that deferred-drop weak-cell misses clear only the active token and preserve
  recoverable `BrokenIdle` for finalized-clean ordinary children while retiring partial/dirty/active/
  `InFlight` deaths; that `Discard`/`Close` refreshes stale `None` RX probes before checking
  `pre_unscannable`; that a matching deferred `Drop` entry is bound to its disposition under
  `lifecycle` even if a later probe saw a free cell; and that `self.multiplexer` is cloned *before*
  every final RX/epoch snapshot under `lifecycle` so commit reads `is_stopping_or_dead()` without
  blocking on `self.multiplexer` after validation.
- **Direct non-I/O retry of inconclusive RX probes, pre-reconcile mux cloning in cache push, and
  fenced reconciliation of non-prefix late epochs in guard final recheck.**
  Check that op-first reset-guard drop and child check-in/drop retry inconclusive (`Some(None)`)
  RX probes via the direct non-I/O helper just before deciding (preserving earlier positives) so
  `task_wanted` or a cleared hold on a free cell never aborts healthy siblings; that
  `finish_cache_push_inner` clones `self.multiplexer` *before* pushing or reconciling evicted
  entries so no blocking mux lock sits after evicted `A`'s last check; and that a reset guard's
  final recheck reconciles a non-prefix late epoch after disposal `Done` inside the same
  `lifecycle` lock via the fenced cached verifier (retiring immediately on fatal/txn while keeping
  nonfatal class-16 alive and re-arming `Reset`).
- **Uncached `Done` queue scanning on guard/verifier late epochs, and sticky dirty-RX on rejected
  nonempty `DATA` frames.**
  Check that both `ResetCarrierGuard::drop`'s final recheck and `resolve_inconclusive_rearm_rx`
  scan an uncached `Done` session's queue (matching cached entries by exact `(sid, session_ptr,
  checkout_gen)` identity) before deciding rather than retiring unconditionally when `evicted` is
  `None`; and that `dispatch_frame` records sticky dirty-RX (and per-session payload epoch) before
  returning `Err` on every rejected nonempty `DATA` frame across both `SmpDriver::poll_reads` and
  inline `read_held` (`Buffered` and `Taken`) so an idle connection never enters `BrokenIdle`
  after discarding uninspected payload.
- **A configuration knob tested alone hides its interactions.** For each new or changed
  knob, list the other knobs acting on the same response or frame path and look for a
  cross-product test asserting both effects, or a documented exclusion that fails
  loudly. A setter that silently resets other settings is the same defect. Transport kind
  is such a knob for any rule on what one write or read may hold, such as coalescing or
  frame and record boundaries: TCP is a byte stream, but SQL Server reads each TLS record,
  and each message on its message-type named pipes, as one unit. Shared memory and LocalDB
  connect over named pipes too, so a rule keyed on TLS versus plaintext misses them.
- **A delegating impl forwards every capability.** A capability query on a trait — what an
  implementor is or can do — has no default body unless that default is right for every impl.
  Then every impl decides, and the compiler flags a new impl that hasn't. An impl holding another
  implementor (`Box<dyn _>`, a shared or extractable handle, a framing or TLS decorator) forwards
  each capability and delegation method to it, unless it changes the answer itself, as a TLS
  engine does. When a change adds such a method, list every impl of the trait as leaf or wrapper,
  and ask for a table test asserting each wrapper reports its inner stream's value, for every value
  it can take. Known gap: `Stream::abort` and `Stream::channel_binding_token` keep default bodies
  that several wrappers do not override (#998).
- **Callers must adopt the generation they were admitted under.** An operation that can
  trigger connection recovery, or race with a sibling's recovery between its validity
  check and its admission, must not keep using a handle or session from the old
  generation. A hook or callback must be installed before the work that can fire it
  starts. Ask for rows where the call itself triggers recovery, where a sibling recovers
  between check and admit, and where the operation fails before the hook would exist.
- **Host-mutating setup scripts must snapshot cleanly, bound verification, and fail closed
  on failed rollback.** Before a setup script mutates runner or OS configuration, ask
  whether its rollback snapshot checks command exit status without `|| true` and validates
  parsed values (rejecting diagnostic text), preserves validated authoritative static
  settings in the fallback list independently of secondary discovery, bounds blocking
  post-mutation verification probes with a process-level deadline, validates all
  overrides before mutation (using symlink-following existence checks like `exists`, not
  `lexists`, when an optional OS config path such as `/etc/resolv.conf` may be a
  dangling symlink), arms cleanup before entering the mutation-to-verification
  window (including unexpected exits and handled signals), and fails closed
  (`exit 1`) if rollback itself fails after failed verification rather than swallowing
  rollback errors with `|| true`. When a timeout or helper wrapper isolates a child in its
  own process group, ask whether it cleans up that process group on every cancellation
  signal the caller handles (`TERM`, `INT`, `HUP`) — preserving exit status and restoring
  prior traps on return — rather than only `TERM`. Require unit tests for invalid
  configuration (confirming no mutation occurs), a failing or malformed snapshot, failed
  secondary discovery with static config, a stalled verification probe, each rollback
  branch returning non-zero, an unexpected post-mutation abort (restoring the exact
  snapshot, preserving failure status, and failing closed if restoration fails), and
  signal interruption during a bounded child asserting both rollback and child-group
  termination (plus pipe EOF).
- **Pipeline-wide wiring guards must discover targets dynamically, and reachability probes
  must stay evergreen.** When a setup step covers every job on a pool or image family, a
  hand-listed wiring test misses existing and future unwired jobs; scan `.pipeline/**/*.yml`
  (resolving delegated step templates) by the actual pool or image selector, keep any
  intentional exclusions in a stale-checked allowlist, and falsify the scanner on unwired
  fixtures. Also ask whether any network-reachability probe copies a pinned toolchain or
  dependency version instead of hitting an evergreen endpoint on the same host.
- **A check that never runs protects nothing.** For each new test target, script test
  or customization file, name the CI step that runs or validates it: a crate missing
  from every CI test list, or a skill whose frontmatter does not parse, is invisible. A
  "passes" claim needs the exit code from a full log on the final head; a filtered or
  remembered run is not evidence. A green CI run is evidence only for the steps it ran:
  check its `Build.Reason` and skipped steps, because manual runs of the PR-validation
  pipeline (definition 2267) skip every step that
  `.pipeline/templates/build-template.yml` conditions on
  `eq(variables['Build.Reason'], 'PullRequest')` — format, clippy, the workspace Rust
  tests and their coverage — and the ODBC Miri steps. Also ask which caller selects a
  template branch a step was added to (an `${{ if eq(parameters.osType, …) }}` arm no
  pipeline passes is dead), whether the pipeline's PR path exclusions skip PRs touching
  only the files the gate guards (such as `.github/**` or `**/*.md`), whether a CI
  filter such as `-E 'test(…)'` covers every test the target declares, whether a test
  drives each gate to its failure, whether any custom heuristic gate is
  paired with valid edge-case controls so it cannot false-positive on inputs the real
  runtime accepts, and whether a recorded provenance field (toolchain, version, commit)
  is compared to its pin. A shell
  gate needs `set -e` and a subshell per `cd`: a failure inside `cd dir && cmd && cd ..`
  escapes `set -e` and runs the later checks in the wrong directory. Ask whether each
  verification reads what its consumer reads, or only reads back its own step's write
  through the channel that made it, which cannot fail.
- **A partial assertion on emitted text is not an identity check.** For generated shell,
  CLI or YAML output, compare the complete independently expected value in every
  emitter branch, including retry, architecture, revision and quoting discriminators.
  A prefix or command-marker assertion survives removal of the consumer-significant
  suffix. Ask for the surgical mutation that must fail, and execute a validator with
  accepted and rejected values rather than checking only that its source text exists.
- **A configurable selector needs a guard that follows it.** When a template or function
  makes an input selectable, such as a producer, output step or artifact family, while a
  validator, pattern or path downstream still hard-codes the default, every override fails.
  Tests that assert only parameter defaults stay green. Ask what happens when each selector
  changes. Require either an inlined value or a test that derives the guard from the wired
  selector and fails when either side changes.
- **A cost gate reads the counter whose scope holds the cost.** A gate that measures one
  cost through counters of different scope, and defaults to one of them, cannot see a cost
  outside that counter: a worker-scoped counter misses I/O work outside that worker pool,
  which only a process-wide counter sees. For each workload class the gate covers, ask
  which counter's scope holds its cost. Ask for a lab-anchored record in which the
  counters disagree, and a validator that rejects an entry that does not name its counter.
  It also reads that counter over the intervals its denominator times. Ask where each
  counter is read relative to the clock, and for a server-side trace, such as an Extended
  Events session, that shows no untimed statement inside a window.
- **Repository state read from a copied checkout carries the copy's config.** A check that
  reads repository state, such as whether the sources are dirty, from a checkout copied
  from another OS reads it through that OS's git config: on a Windows lab, such a copy
  read a clean head as dirty because its `core.filemode` was true. Ask whether the check
  depends on config the copy carries, such as `core.filemode`, `core.autocrlf` or
  symlinks. Ask for a scratch repository with the foreign config, in which plain
  `git status` reports changes the check must not.
- **A recycled buffer is cleared before it is sized.** `Vec::reserve(n)` counts from
  `len()`, so reserving on a recycled buffer that still holds its last contents
  reallocates, copies those bytes and grows the buffer past any bound its pool
  documents. On each reuse path, ask whether the buffer is cleared before it is sized
  (`clear()`, then `reserve_exact(n)`) or sized from its capacity. A pool's own hit and
  miss counters cannot see the reallocation, so ask for a test that asserts the buffer
  itself ([`audit-test-honesty`](../audit-test-honesty/SKILL.md) smell #13).
- **A package README's inventories follow the public surface.** No test reads a README's
  module table or its future-work list, so both drift silently. Compare the table with the
  crate's public modules, and the future work with what the change delivers.
- **A new skill or instruction rule can contradict sibling branches or `Validate`.** When a
  change adds a conditional rule to a multi-branch skill or instruction, ask which decision or
  mode branches it applies to and check every sibling branch and `Validate` bullet for
  contradictions. Also verify conditional requirements state their trigger rather than calling
  the field `optional`, which reads as discretionary. When a rule lists multiple triggers joined
  by `or`, check that each obligation binds only to its matching trigger rather than forcing
  single-purpose skills or instructions to satisfy unrelated clauses; test the wording against
  an existing single-purpose skill or instruction.
- **Multiplexed transport settlement, stamp-time admission, cancellation re-entry, and liveness**
  (full rules and required test shapes in
  [`mssql-tds.instructions.md`](../../instructions/mssql-tds.instructions.md)):
  - *Cancellation re-entry:* after a cancellation future commits and drops before acknowledgement,
    do all cancellation and outbound send paths reject and retire rather than emitting a duplicate?
  - *Cached liveness & per-session close:* do socket-free liveness checks observe driver-published
    shared death before I/O, and do per-session peer-close sends mark only that handle dead?
  - *Post-drain cleanliness & unvalidated withdrawals:* does every settlement, tail, pre-send, and
    cancellation exit re-check every inbound buffer tier (preserving clean no-skip closes), guard
    multi-packet validation state with an RAII drop guard, and retire the shared connection when an
    unvalidated withdrawal fails, drops, or meets peer close?
  - *Terminal tokens before framing tails:* is request completion recorded before awaiting the
    framing tail across every accepted terminal token kind/status, with a drop guard during the
    tail?
  - *Stamp-time receive checks:* are pre-send receive-queue checks repeated where frames are stamped
    (including bytes buffered in the stream reader once a header prefix names its frame), rolling
    back start facts only on live-connection refusals and settling dropped queued senders as sent?
- **Dark-launched mode guards and shared teardown contracts.** When a PR adds a dark-launched mode
  claiming the existing path is unchanged, check every new guard/drain for a mode gate (tested in
  both directions) and grep callers outside the diff for comments citing changed teardown ordering.
- **An overlapped CI resource can be pruned by intervening housekeeping, and unbounded
  CLI calls bypass scripted teardown** (full pipeline rules in
  [`pipelines.instructions.md`](../../instructions/pipelines.instructions.md); timing
  test smells in [`audit-test-honesty`](../audit-test-honesty/SKILL.md) smell #12):
  - *Overlapped resources:* when a pull or setup step moves ahead of intervening
    wrappers (such as container runners pruning unused images under disk pressure),
    check that the resource stays referenced until the consumer step, is released on
    both success and early failure, and is tested against a real pruning trigger.
  - *Bounded startup & fast helper tests:* in CI startup helpers, check that preflight,
    launch, readiness, diagnostics, and cleanup are all bounded under one absolute
    deadline capped inside the outer step timeout, tested with delayed/stalled CLI calls
    whose injected delays alone exceed the budget without relying on incidental polling
    overhead; check that serial helper tests use validated fast overrides and minimal
    budget-exceeding delays rather than production poll/kill-grace sleeps (`sleep 2` /
    `sleep 5`).
  - *Whole-second clock tests (`date +%s`):* check that no `1s` budget can truncate to
    `0` before the tested command starts or expire a nominally-succeeding call sharing a
    per-call timeout with a hanging call (use `>= 2–3s`), that tests never assert a
    single branch message or multi-iteration count against a live deadline shared by
    multiple bounded calls (use a hang-then-succeed fixture or a deterministic fake
    clock instead), and that elapsed ceilings still fail if a mutant substitutes a
    sibling timeout knob.
- **A skill can leave its edit boundaries, ownership rules, or verification workflows unnamed.**
  When a PR adds or revises a skill or instruction, ask what an unattended run would have to guess
  for each responsibility the file actually takes on: when it restricts editable paths, confirm
  the editable path allowlist is defined explicitly, along with which companion or other guidance
  files stay read-only; when it routes rules to owning docs, confirm ownership uses or points to
  the guidance-home table in [`address-review-feedback`](../address-review-feedback/SKILL.md)
  step 5; when it gates delivery on checks defined in a CI workflow, confirm verification points to
  the authoritative CI workflow(s) rather than naming "relevant checks" or copying commands.
- **Catch-up barriers and synchronous reuse predicates that trust a cached epoch, idle flag, or
  non-empty read buffer can certify unread/incomplete events or dead transports as safe.** When an
  async barrier waits on the current epoch without minting a fresh generation, a synchronous reuse
  check short-circuits on `acknowledged == current` / idle state without checking liveness and
  draining inline, or a read pass acknowledges catch-up / returns `WouldBlock` on `Poll::Pending`
  while partial inbound frame bytes remain in `rx`, ask whether initial epoch 0, streaming entry,
  a prior catch-up, a newly arrived frame/EOF on an idle stream, or a split `FIN` header buffered
  in `rx` lets the check return `true` prematurely; require minting a fresh generation per async
  wait, synchronous draining + liveness/busy rejection (including `is_connection_dead` on `Pending`
  for stale `current_thread` EOF), `yield_now` *before* minting the catch-up epoch in async
  catch-up barriers so an already-runnable driver cannot acknowledge it before `current_thread`
  `park_yield` turns the I/O driver, clean-frame-boundary (`rx.is_empty()`) gating on catch-up
  acknowledgment, and regressions for every case including real loopback `TcpStream` on a
  `current_thread` runtime with both idle and already-runnable drivers.
- **Per-site build argv tests miss new unguarded release paths and Cargo/RUSTFLAGS overriding
  profile flags.** When a crate relies on an explicit `cargo rustc` flag convention to keep a
  release profile option active (for example, `lto = true` on a mixed `cdylib`+`rlib` manifest),
  ask whether a small dialect-agnostic fail-closed static scanner parses YAML (including `${{ if
  }}` env/variable arms), universally scans every `cargo` invocation (including `$(...)` and
  multiline `-c` strings, checking pre-`--` `--crate-type`, allowlist counts, and publish paths),
  and fails closed on any non-full LTO setting without emulating shell grammar, whether a PR-run
  CI job captures exact OS-level `rustc` argv via `RUSTC_WORKSPACE_WRAPPER` (failing closed if a
  wrapper is already set, forcing a non-`Fresh` compile, and walking tokens left-to-right for
  effective last-flag full LTO and exclusive crate-type output), and whether sibling build READMEs
  (such as test-harness guides) were updated alongside the crate README.

## Reviewing Alongside Other Reviewers

When handed findings from a bot or another agent, adjudicate rather than forward.

- Verify the mechanism against the code, then verify the *proposed fix* too. A remedy
  can be broken independently of the diagnosis being right.
- **Bot findings assert source and spec facts that often do not hold.** Check each
  one against the actual file. Withdrawn examples: `SQL_ATTR_CURSOR_TYPE` is
  `SQLULEN`, not the `SQLUINTEGER` the finding claimed; `ProcessRow` never reads the
  field it said to cache; `DoDD()` has no version gate. Their "this issue also
  appears at lines X, Y, Z" lists are worth checking individually — two PRs found
  those extra locations were unrelated code.
- Check whether the thread has already been raised and answered. A restatement at a
  higher severity is not a new finding, and the existing reply usually contains the
  reason the obvious fix was declined.
- Reframe severity when the mechanism is real but the impact argument is not. Say
  which part you kept and which part you corrected.

## Posting the Review

Only after explicit confirmation, or under the automation carve-out in step 6.
The mechanics that otherwise fail silently — inline comments needing the API rather
than `gh pr review`, diff-hunk anchoring, `--paginate` when verifying — are in
[posting.md](./posting.md).

## Output Format

1. **Summary** — 1-3 sentences: what the PR does and overall assessment. For new features, include what you referenced to verify correctness.
2. **Findings grouped by severity:**
   - **Blocking** — must fix before merge (bugs, security, breaking changes without
     handling).
   - **Suggestion** — should consider; improves quality but not merge-blocking.
   - **Nit** — minor/optional (style, naming, typos).
3. Each finding for a specific `file:line` gives a concrete fix or a focused code
   snippet — not just "this is wrong." Leave the comment at that line so it carries
   context and can be tracked to resolution.
4. **Skill drift** — one line per observation, or `none`. Report it every time; a
   section left off is indistinguishable from one nobody checked. This is a note to
   the human, not part of the posted review. Exception: for suspected or confirmed
   security vulnerabilities, emit only `Private MSRC reporting required` without
   details, as described below.

## Reporting Skill Drift

You are the only reader who sees both this file and what the code actually did, and
that pairing is gone the moment the review ends. Reconstructing it later from the
thread is far more expensive than a line written now.

Report when:

- You retracted or downgraded a finding after checking it — most of all one this file
  told you to check anyway.
- A defect got past the checks in this file, whether CI, a human, or a later PR caught
  it.
- A fact here no longer matches the repo: a constant, a path, a workflow behavior, a
  known-failure list.
- A step cost time without changing the outcome, or you raised a class of finding that
  a lint, test, or CI check could have caught before review.

**Security vulnerabilities are excluded from public drift reporting.** For suspected
or confirmed vulnerabilities, follow the private Microsoft Security Response Center
reporting process linked from [SECURITY.md](../../../SECURITY.md):
<https://aka.ms/SECURITY.md>. Do not create public issues or comments containing
vulnerability details, even with secrets redacted. This applies to interactive and
unattended runs; authorization to file drift does not authorize public disclosure.
For such observations, the required drift output and any chat fallback must contain
only `Private MSRC reporting required`, not the prepared report. Do not include
vulnerability details or evidence in review/chat output or unattended logs; reserve
them for the private reporting process. The marker indicates a required next step,
not that a report has been submitted.

Search before filing, including closed issues, using distinctive terms for the underlying
drift mechanism. The same mistake can recur in different functions, tests, or files;
use the local symbol only as an optional additional query. Recurrence belongs on the
existing issue, where it is the evidence that promotes it:

```bash
gh issue list --repo microsoft/mssql-rs --label skill:code-review --state all --limit 1000 --search "in:title,body,comments <drift mechanism terms>"
```

Search includes comments because recurrence evidence is appended there. If the result
count reaches the limit, split the query into non-overlapping `created:` date ranges
and inspect every range; a truncated or failed search cannot establish that no match exists.

Read potential matches to confirm they describe the same drift, not just the same symbol.
If a match exists, append the structured report below as a comment and do not create a
new issue:

```bash
gh issue comment <number> --repo microsoft/mssql-rs --body-file <path>
```

Only if no match exists, file a separate issue for the observation, with the evidence
rather than a conclusion. Interactively, use the form so it prompts you for the fields:

<https://github.com/microsoft/mssql-rs/issues/new?template=code_review_skill_drift.yml>

`gh issue create` does not apply the form, so write the body yourself with the same
required headings. For each dropdown, select one exact option from
[the form](../../ISSUE_TEMPLATE/code_review_skill_drift.yml), rather than an alias or
the full option list. An issue missing the required fields is a note, not something a
later pass can promote:

```markdown
<!-- Do not report suspected or confirmed security vulnerabilities in public issues or comments, including as skill drift. Follow the private Microsoft Security Response Center reporting process at https://aka.ms/SECURITY.md instead. Redacting secrets does not make vulnerability details safe to publish. -->
<!-- Before posting an issue or comment, redact sensitive information from all report fields and evidence, including commands, output, and diff excerpts. Do not include connection strings, passwords, access tokens, customer data, or non-public source. -->
### Drift class
<one exact option from the form's Drift class dropdown>
### Where it happened
<PR, review thread, or comment URL; for a local review, repository and base/HEAD commit IDs>
### What the skill says today
<quote the bullet, or state that nothing covers this>
### What actually turned out to be true
<the observation, in the terms a future reviewer would need>
### Evidence
<redacted file:line, command and output, or thread where it was settled; include only a redacted relevant diff excerpt for uncommitted changes>
### What it cost
<one exact option from the form's What it cost dropdown>
```

For a new issue only:

```bash
gh issue create --repo microsoft/mssql-rs --label skill:code-review \
  --title "[review-skill] <one-line drift>" --body-file <path>
```

These issues are the queue a periodic maintenance pass reads, so one that isn't acted on
immediately is still doing its job. The bar is whether a future review would repeat the
mistake — a one-off you could not have anticipated is not drift. The confirmation and
authorization rules in step 6 apply to both issue creation and comments. Unattended
runs capture these too, with the same body, but write only when the run explicitly
authorizes that action; permission to post a PR review alone does not authorize issue
writes. Otherwise, include the prepared report in the chat output without posting it,
except for security-related observations, which use only the private-MSRC marker above.

## Principles

- **Question a departure from the reference drivers before auditing inside it.** When
  a change diverges from `msodbcsql` / `SqlClient` / `mssql-jdbc` behavior, the
  divergence is the first thing to examine — hardening a path that shouldn't exist is
  wasted review. If a PR's own design doc reaches opposite conclusions in two places,
  that contradiction *is* the finding.
- Distinguish facts (verified in code) from concerns (worth checking). Don't state
  guesses as defects. Say what you ran and what you read.
- **An unavailability is a claim, and it carries the same burden as a defect.** Write
  "I could not check X" only after recording the attempt: the response, the timeout
  after a bounded wait, or that the tool isn't in this session's inventory at all.
  Keep two categories apart: *the environment cannot do this* needs a failed
  invocation or a confirmed absence, while *the defect is inherently untestable*
  (process teardown, a TOCTOU window) needs only an argument and stays valid.
- If a change is correct, don't invent problems. An empty severity group means "none
  found" — say so briefly.
- Reviewing is not merging. The PR author owns the merge — never merge someone
  else's PR.
