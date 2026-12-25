# Changelog

All notable changes to this project are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.3.4] - 2026-12-25

### Fixed

- An Antigravity account could show too much usage for days: 43% of the week used while Google and `agy` said 33%. Since 1.2.8 usagio ignored any reading lower than the last one until the reset time changed, but Google can lower an account's usage without moving its reset. usagio now always shows what Google reports now: used is 100% minus the remaining share.

## [1.3.3] - 2026-12-23

### Fixed

- After a Homebrew upgrade the macOS menu bar app could disappear, and auto-swap with it, until the next login. usagio restarted itself in a way that made macOS check the new version against the old version's signature and block it. It now registers its login item again, which starts the new version. (The upgrade to 1.3.3 itself is still restarted by the version you have: if the icon disappears, run `usagio install` once.)

## [1.3.2] - 2026-12-23

### Fixed

- If Claude or Codex ever stops accepting the client ID usagio refreshes logins with, usagio no longer marks the accounts it refreshes as needing a new sign-in. The logins are kept, and the log says usagio needs an update.
- usagio identifies itself to Claude with the version of Claude Code installed on your machine instead of a fixed one, so banked limit resets stay available as Anthropic raises the minimum version.

## [1.3.1] - 2026-12-23

### Fixed

- An Antigravity account signed in with agy 1.6 showed as "no subscription" and auto-swap left it, although it had a plan and room. Google refuses requests for these logins unless they carry a header agy 1.6 sends; usagio now sends it. If Google ever turns down usagio's request again, the account keeps its last reading and plan instead of being called unsubscribed.
- Google's quota service often accepts a request and never answers. usagio waited 15 seconds and gave up until the next poll; it now gives up after 4 seconds and asks again, up to four times.
- Refreshing an Antigravity login no longer depends only on sign-in client IDs built into usagio: it also tries the ones in the installed `agy`, and reads them again when agy updates itself.

## [1.3.0] - 2026-12-18

### Changed

- Auto-swap no longer switches at a fixed 99%. It watches how fast each account is being used and switches just before it would run out: it estimates where usage really is right now, adds what the next check and the switch itself will use (with a 25% safety margin), and leaves when that reaches the limit. A slow weekly trickle now uses the account to about 99.9% instead of leaving a point or more unused, and a fast session burn leaves a little earlier, so Claude Code is not stopped mid-task by a refused request.
- Claude and Codex report whole percents, so a reading of 99% can still have up to a point of room. An account at 99% is no longer treated as used up; it is when it reads 100%. The menu shows it as locked only at 100%.
- Near the end of an account that is burning fast, usagio reads its usage more often (as often as every 30 seconds) and checks the account it will switch to ahead of time.
- The Auto-swap setting now reads "On (switch just before an account runs out)". `usagio watch --trigger <pct>` still sets an explicit lower switch point.
- One model decides whether an account is used up or worth switching to, and the swap engine, the menu rows, the menu-bar title, manual picks and the usage poll all ask it, instead of each comparing percentages to its own cutoff.

### Fixed

- An account with too little room left to be worth switching to (an Antigravity account at 99.97%, 0.03% left) looked available: its row showed 99.97% and the menu-bar title said "Switch", while auto-swap rightly never switched there. "Usable" is now one answer per account, the swap engine's own: an account that isn't usable shows as locked with a countdown to its reset in its row and the menu bar, and auto-swap no longer serves onto it.
- The menu-bar title no longer says "Switch". When the active account is used up it shows that account's own countdown; moving to an account with room is auto-swap's job.
- Picking an account that is used up (or within a point of it) now keeps you on it until it resets. Before, auto-swap switched you away within a couple of minutes as soon as any other account had a sliver of room.

### Known limits

- An account that sat idle and then suddenly gets a very large burst has no recent pace to go on: its first refused request switches it at once, as before.

## [1.2.9] - 2026-12-16

### Fixed

- Accounts without a subscription were ordered by email only, so a lapsed account still counting down its last paid week (e.g. "4d 15h") could sit below one that just reads "Free". Lapsed accounts still come after every subscribed account, but now order by that last week's reset (still running first, soonest first), then by email once it's over.

## [1.2.8] - 2026-12-15

### Fixed

- Antigravity percentages kept jumping (99.4% → 100% → 99.4%) and usagio swapped onto accounts that were really used up, then straight back off. Google's quota API answers from copies that lag: seconds apart the same account reads "used up" and then an older 99.x%. A window's usage only rises until its reset, so for Antigravity usagio now keeps the higher reading for the same reset time; a real reset (new reset time) still shows at once.

## [1.2.7] - 2026-12-15

### Fixed

- The menu still showed an Antigravity account with room left (e.g. 99.71% weekly) as used up and rounded it to "100%", and usagio stopped re-reading such inactive accounts until their reset: the menu and the poll used their own 99.5% cutoff, separate from the swap engine's. Each provider's used-up percent now comes from one place (`Provider::blocked_pct`), shared by the swap engine, the menu and the poll. Antigravity's is now 99.99%, since Google only refuses at 100%.
- A fractional reading just under 100% shows one decimal, rounded down (99.7%), instead of rounding up to "100%".

## [1.2.6] - 2026-12-15

### Fixed

- Antigravity kept swapping away from an account with room left (99.38% weekly, session 23%) to one that was really at 100%, every few minutes, even after a manual pick. usagio treats 99% as used up because most providers report whole percents (99 can mean 99.9), but Google reports exact fractions and 99.38% still serves requests. A provider can now set its own "used up" percent; Antigravity's is 99.9. The same threshold now also decides a manual pick's tier and whether the active account's usage is re-read.
- After an Antigravity swap, agy sessions that are already running stay on the old account: agy's CLI keeps its login in memory and never re-reads the keychain mid-session (checked against agy's binary and live). usagio now posts a notification when it swaps while agy is running: quit agy and run `agy -c` to continue the conversation on the new account.

## [1.2.5] - 2026-12-15

### Fixed

- Antigravity account swaps never reached agy. agy (since about 12-13) keeps its login in the keychain item `gemini` / `antigravity-unified`; usagio still wrote only the old `gemini` / `antigravity` item, which agy ignores, so agy stayed signed in to the exhausted account and kept renewing it. usagio now writes the chosen login to both items, verbatim, and reads the unified item first. A new `agy` starts on the swapped-in account; a running agy is expected to pick it up on its next request.
- Antigravity logins made with agy's newer unified Google sign-in (stored with `"unified": true`) belong to a second OAuth client that rejects usagio's refreshes with `unauthorized_client`. usagio now tries both of agy's clients before flagging a login for re-login.

## [1.2.4] - 2026-12-10

### Fixed

- Antigravity sign-in from the menu ("Sign in to a new account…", "Renew login…") failed with Google's "This browser isn't supported anymore" page: Google refuses sign-in inside an embedded web view, which usagio's sign-in window is. Antigravity sign-in and "Open account…" now open in the default browser; the account being renewed is still pre-selected.

## [1.2.3] - 2026-12-09

### Fixed

- `usagio context --provider antigravity` now counts exactly what agy puts in its system prompt, checked against a captured agy 1.5.27 request: skills in `~/.agents/skills/` are included (they were missed), each skill counts as agy's one-line `- name (path): description` entry, `disable-model-invocation` skills and agy's own built-in skills are left out, `always_on` rules count without their frontmatter, and `model_decision` rules count as agy's `- file://path: description` line.

## [1.2.2] - 2026-12-09

### Added

- Antigravity has the same features as Claude and Codex: `usagio start` / `usagio continue` launch `agy` (`agy --continue` resumes its latest conversation); `usagio login` / `usagio renew` and the menu's sign-in sign a Google account in through the browser with agy's own OAuth client; `usagio context --provider antigravity` (or `agy`) audits what agy injects every turn — AGENTS.md / GEMINI.md, rules by `trigger`, skills, custom agents and MCP servers, as agy's docs describe; and the menu shows the account's Google AI credit balance when it is above zero, as agy's `/credits` does.
- A test fails the build if any account-switching provider lacks one of those features.

### Fixed

- Antigravity usage always read 0%. usagio's User-Agent lacked agy's `cli/` segment, and for such a client Google's quota summary leaves out the "Gemini Models" group, the quota agy's default models draw on; the untouched "Claude and GPT models" group stood in for it. usagio now sends agy's own User-Agent and reads the Gemini group's 5-hour and weekly limits, matching `agy /usage`. A summary without a Gemini group now shows usage as unknown (and logs why) instead of 0%.
- Antigravity token refreshes and usage reads failed about every 50 minutes with "Connection reset by peer": they reused a keep-alive connection Google had already dropped. Antigravity calls now open a fresh connection each time.
- `usagio.log` gained an `epoch_end` line every poll for an untouched window whose reported reset slides forward (Antigravity reports `now + 7 days` until a window is first used). A window now counts as reset only once its old reset time is reached or its usage falls.

## [1.2.1] - 2026-12-08

### Changed

- Auto-swap uses every account to the end: it switches at 99% (the first reading that counts as used up) instead of a user-chosen threshold. Near the limit the active account is read every 30 s from the rate-limit headers, so the old 95% buffer only left usage unused. Settings ▸ Auto-swap is now Off / On (switch at 99%); a `trigger_pct` saved by an older version is kept in `state.json` but ignored.
- Each auto-swap decision in `decisions.<month>.ndjson` lists every candidate in rank order, with its tier and the checks behind it (`ready_basis`, `verified`, `post_leave_ok`, `trigger_latched`, weekly reset, runway).

### Fixed

- Auto-swap could pass over the account whose weekly usage resets soonest. An account you had switched away from, whose last reading predated the switch, ranked behind every Ready account and was never read again, so a later-resetting account won. A missing post-leave reading now gates only the switch, not the ranking: the account ranks by its reset, is read, and is chosen once the reading confirms room.

## [1.2.0] - 2026-12-08

### Added

- Antigravity (Google's `agy` CLI, Gemini on Google AI Pro/Ultra) as a provider: capture its login, see each account's Gemini quota (polled with each account's own token, so inactive accounts stay current), switch accounts by rewriting agy's keychain login, and refresh logins. Refreshing needs `agy` installed.
- `usagio report --provider <slug>` picks which provider's accounts the report covers (default: the first provider with history).

### Changed

- Every provider now runs through one code path. Claude used its own (account storage, polling, switching, token refresh, plan/profile refresh); it now uses the same one as Codex and the rest, with Claude-only behaviour (profile refresh, prepaid balance, reset claims) behind provider hooks.
- `state.json` moves to schema 3: Claude's accounts move from the top-level list into `providers.claude`, like every other provider's. The move happens once, on first run; older usagio versions can't read the new file.
- Threshold, pace and reset-back notifications, the usage history and swap counts now cover every provider, not only Claude. History lines carry a `provider` field.
- Auto-swap leaves an account earlier. Providers report whole percents, so a reading of 99 can be one request from the limit: 99 now counts as used up (never a target, leave now) and a draining account moves at 98 instead of 99. Over the trigger, the active account is read every 30 s instead of 60, and when the active account is draining or blocked, candidate checks are no longer held back by the per-minute request cap (the per-cycle and hourly caps still apply).
- Faster, precise usage near the limit: once the active Claude account is within 5 points of the trigger, usagio reads its usage from the rate-limit headers of a minimal Messages request (Haiku, zero output tokens, ~33 input tokens) instead of the usage endpoint, which rate-limits polling. An account the usage endpoint answers 429 for is read the same way. A window the API reports as rejected counts as 100%.
- An expired Antigravity login on the active account is refreshed by usagio when agy isn't running to refresh it (Google refresh tokens survive reuse, so agy's copy stays valid).
- Claude's Opus weekly limit shows as a per-model limit ("Opus 7d") with the others, instead of its own column.
- `usagio list` shows one section per provider. `switch`, `capture` and `renew` with no account or provider use the first registered provider that applies (Claude).

## [1.1.14] - 2026-12-04

### Added

- ⌘W on macOS (a Close item in the window's menu) and Ctrl+W on Linux and Windows close usagio's sign-in and "Open account…" windows, as their close button does; closing a renew window cancels that renew.
- Those windows fill the account's email into the sign-in page's email box (ChatGPT, OpenAI, Claude) once per page, never over what's already typed, so a first ChatGPT sign-in from "Open account…" is Continue plus the emailed code. "Sign in to a new account…" has no account yet and fills nothing.

## [1.1.13] - 2026-12-04

### Added

- "Open account…" in each Claude and Codex account's menu opens that account's page (Claude: usage settings; Codex: ChatGPT account settings) in its own usagio window, using the cookie store the account signs in with, so several accounts can be open side by side, each signed in as itself. Claude opens signed in already. ChatGPT keeps a web session separate from the Codex sign-in, so it asks for one email code the first time per account and stays signed in after; the OpenAI session that sign-in leaves also lets later Codex renews of that account skip their code. Closing the window changes nothing in usagio. Where no usagio window can be shown, the page opens in the default browser.

### Fixed

- A failed renew (1.1.11) now redraws the menu straight away; the menu's change check didn't include it, so it could wait for an unrelated change.

## [1.1.12] - 2026-12-04

### Changed

- Confirmation dialogs are shown through the platform layer instead of an OS check in the menu code. No behaviour change: the macOS dialog still runs off the main thread (1.1.7). This restores the rule the `strict_cfg` test enforces, which had been failing since 1.1.7.
- A test that still expected a lapsed account to show no "updated …" line (1.1.9 added one) now matches the app.

## [1.1.11] - 2026-12-04

### Fixed

- A renew that fails now stays on the account's row as `⚠ renew failed`, with the reason in its menu (`⚠ Renew failed: … — try Renew login… again`), until a sign-in succeeds. Before, the failure only flashed a notification and the row went on asking for a renewal as if none had been tried. Closing the sign-in window yourself isn't a failure and shows nothing.
- `usagio renew` in a terminal now shows in the running menu-bar app at once, like a renew from the menu: the renewal is recorded in `state.json`, so the app's next poll clears the account's old error and fetches it even when it's at its limit.
- The `login_failed` log line now names the account being renewed.

### Changed

- CI runs the unit tests on macOS for pull requests into `dev`, so a broken test is caught there instead of at the `qa` promotion.

## [1.1.10] - 2026-12-04

### Fixed

- Renewing a login now shows at once: the account's old error clears and it is refetched straight away, even when it's at its limit. Before, a used-up account (one waiting for its reset) kept its `⚠ error` until that reset, as if the renewal hadn't worked, because a locked account isn't polled and only a successful fetch cleared the error.
- A Claude sign-in no longer fails with "couldn't read the signed-in account's profile" when the connection drops right after you sign in. The sign-in code is already used by then, so the failure meant going through the sign-in page again; usagio now asks for the profile up to three times (after 1s and 3s) when the connection drops or the server errors.

## [1.1.9] - 2026-11-19

### Changed

- An account whose subscription lapsed now shows when its last week resets, like any other account: the row counts down to the weekly reset (red while the week is used up), and its menu reads `Plan · Free` with the weekly lock, per-model limits still running, and when it was last updated. Renewing before that reset picks the old week back up instead of starting a fresh one, so this is when to renew. Once the reset has passed the row goes back to showing `Free`.

## [1.1.8] - 2026-11-18

### Added

- The usage history now records each reading's scoped limits (Claude's Fable weekly bucket) and the resets banked on the account, with what each would clear. A row always lists its resets (`"grants":[]` when there are none), so a reset disappearing between two readings shows exactly when it was used, including one used outside usagio.
- Using a reset writes a line to the decisions log: the reset, the outcome, what the server says it cleared, and the account's last reading before the claim. With the reading the forced poll writes right after, this shows what each kind of reset really does.

## [1.1.7] - 2026-11-18

### Fixed

- Confirmation dialogs (use a reset, remove an account, a restore that drops accounts) no longer freeze the menu-bar app on macOS. None of their buttons worked, Cancel included, until the app was killed. The dialog was shown on the app's main thread and blocked it; it is now asked off that thread and the confirmed action runs once you answer.

## [1.1.6] - 2026-11-18

### Changed

- Resets are one short row each, named by what they clear: `🎁 Session`, `🎁 Session + Weekly`, `🎁 Weekly`, `🎁 Extra usage`. Two resets are two rows. Click one to use it; the confirmation has the details. Rows that wouldn't clear anything now are shown but not clickable. Replaces the 1.1.5 header and "→ Use … · clears …" rows, which didn't fit the menu.
- A launch reset on a weekly-capped account (it clears only the extra-usage allowance) is named "Extra usage" in the menu, dialog and notification instead of a bare "reset".

## [1.1.5] - 2026-11-17

### Fixed

- Clicking a reset now spends the reset you clicked. With a session reset and a session + weekly reset both banked, usagio always spent whichever the server listed first (often the full one), so the weekly reset was used when only the session needed clearing.
- A successful claim is reported as applied. The claim endpoint names its outcome `result`; usagio only read `status`/`outcome`, so a reset that worked showed "No reset applied: unknown".

### Changed

- The reset section of an account submenu says how many resets you have and how to use one ("🎁 2 resets available · click one to use it"), then one clickable row per kind with what it clears ("→ Use session reset · clears 5-hour 100%"). Session-only resets are listed first.
- The claim confirmation names the reset, shows the weekly % it leaves alone, points to the session reset when you picked the full one while both are banked, and lists what stays banked. The extra-usage line is gone. The success notification says which limit was cleared.

## [1.1.4] - 2026-11-10

### Fixed

- Claiming a reset on an account auto-swap had just left now switches back to it on the next poll. The claim forgets auto-swap's leave memory for that account (the 60 s post-leave settle and leave latches), which had kept the freshly cleared account unservable and left you on a blocked one until you swapped by hand.

## [1.1.3] - 2026-11-10

### Fixed

- A reset grant only counts as ready to claim when a limit it clears has usage on it. Claude reports `usable_now` for weekly-capped accounts whose grant clears only the empty extra-usage allowance; claiming one spent it for nothing. The claimed account's cache is now expired so the next poll re-checks it, and every claim outcome is logged (`event=reset_claim`).

### Changed

- Reset rows name the reset ("Session reset ready", "Weekly reset ready", "Reset saved · won't clear weekly"), merge identical grants into one counted row, and show expiry only within 14 days. 🎁 on the account row and title marks ready resets only.
- The claim confirmation lists what the reset clears with current usage, says when the weekly limit is not reset, and how many resets remain.
- Account submenus hide "Credits · 0" and show the weekly forecast without repeating the % ("Weekly runs out in ~6h 5m"); no row when there's no pace yet.

## [1.1.2] - 2026-11-04

### Fixed

- The menu-bar app no longer crashes about a second after launch on macOS 27. The 1.1.1 startup clean-up of old sign-in sessions called WebKit before WebKit was initialised; it now initialises WebKit first. A macOS startup smoke test in CI launches the real app and fails if it exits.

## [1.1.1] - 2026-11-04

### Fixed

- Codex accounts are keyed by email + ChatGPT workspace, so two workspaces under one email no longer overwrite each other; existing entries migrate on load, and labels show the workspace only when an email is shared. Usage requests send the `chatgpt-account-id` header, token expiry follows the access token like the Codex CLI, and login falls back to port 1457 when 1455 is busy.
- A new sign-in replaces an open sign-in window for the same provider instead of failing on its port; orphaned per-account web sessions are cleaned up; `localhost` redirects bind IPv6 too so another process can't intercept them.
- A failed refresh only flags re-login if the token it sent is still the saved one. Codex daemon timeouts kill the whole process tree; daemon identity checks are locale/time-zone safe; reset epochs tolerate Codex's jittering reset times.
- Prepaid balances use each currency's real decimal places and are fetched at most every 10 minutes; tokenless Claude entries are preserved instead of dropped; `~/.claude.json` is parsed once per poll; the credential watcher debounce is bounded; the Windows tray no longer busy-polls.
- `usagio context` follows each tool's real config rules: opencode config merging, CLAUDE.md `@` imports, Claude plugins, and Codex MCP `env_vars`/`cwd`.
- Security: rustls 0.23.46, glib VariantStrIter fix (GHSA-wrw7-89jp-8q8g) backported, and website dependencies updated.

### Changed

- Internal restructuring: `main.rs` and `menubar.rs` split into focused modules, the provider trait split into capability traits, and the state lock is now a token required by state-changing functions. No user-visible behaviour change.
- Sign-in: when the preferred fixed redirect port is taken on either IPv4 or `[::1]`, the login now falls back to the provider's registered fallback port (1457 for Codex) instead of failing.
- Switching to the already-active Claude account now adopts the vendor slot's token under the state lock, as every other active-account adoption does.
- An unchanged `state.json` is no longer rewritten (with its rolling backup rotated) just because another process serialized the same state in a different key order.

## [1.1.0] - 2026-11-03

### Fixed

- macOS: with `CLAUDE_CONFIG_DIR` set, switching now writes the per-directory keychain item Claude Code reads (`Claude Code-credentials-<hash>`), so the active login and the displayed account no longer diverge.
- Switching no longer discards a renewed Claude login whose vendor write failed, no longer commits an account removed mid-switch, and a queued CLI switch can no longer overwrite a newer menu pick.
- Manual holds are judged against the saved trigger while auto-swap is off; the leave latch is keyed to the window that caused the leave; future-stamped usage readings are treated as stale.
- Unlimited-credit accounts count as able to run on credits. Reset notices fire only for windows that were meaningfully used; pace alerts no longer fire from last week's slope on the reset tick.
- The menu shows refresh errors on the account row, "Refresh usage now" reports failures, expired logins show as expired, and the watchdog escalates correctly while a keychain failure is unresolved.
- State backups and diagnostic dumps are no longer pruned wrongly after a clock change; the context ledger counts project `.claude/skills` and `.claude/agents` and follows Codex/opencode instruction-file rules.
- Windows: resolve the home directory from `HOME`, else `USERPROFILE` (empty `HOME` counts as unset) for `~/.claude.json`, Claude credential watching and the Codex `auth.json`.
- Linux/Windows: Claude account switch and capture now use `~/.claude/.credentials.json`, the file Claude Code reads, instead of the OS secret store. A stale "Claude Code-credentials" secret-store entry from earlier versions is orphaned and harmless.
- Auto-swap now moves to the ready account whose weekly limit resets soonest, so remaining quota is spent before it expires. Previously it chose the account with the most runway unless a reset was within 6 hours, which picked a fresh account over one 6 hours from losing its room. Accounts without 15 minutes of runway are still skipped. The engine now matches the menu order.
- The stuck-swap notice now names the soonest time any account unlocks (session or weekly), not the soonest weekly reset. A pin set while a swap was being verified is respected, and a missing target reading shows as a dash rather than 0%.
- Burn-rate forecasts keep sub-hour precision, ignore samples from before the last reset, and show "lasts to reset" when the window resets first.
- Pace alerts no longer fire for a projection that lands after the weekly reset. A window reset now needs a real drop, and a threshold crossed in the same reading as a reset still alerts.
- Refreshing a vendor-owned login now fails closed if the vendor slot or saved state cannot be read, keeps the saved refresh token when the vendor copy has none, and no longer matches a uuid-only saved account to an unrelated identity.
- History and decision log lines are written in a single write; the month cache notices appends that keep the same modified time, is patched on append instead of re-parsed, no longer holds its lock while parsing, drops months no reader needs, and expired history is pruned when a long-running daemon moves to a new month.
- Credits in different non-dominant currencies are no longer ranked by raw amounts, the blind projection applies only to windows that were near the threshold, an out-of-range usage value can no longer crash scheduling, and a failed watcher respawn no longer clears the keychain failure count.
- A malformed provider account entry in `state.json` no longer drops the provider's other accounts; it is preserved as `unparsed_accounts` and re-parsed on each load. Downgrading to an older build that does not know `unparsed_accounts` will discard those preserved entries on its next save (a rolling backup under `backups/` still holds them).

### Changed

- `usagio rm` now removes Codex accounts as well as Claude accounts, and accepts `claude:` and `codex:` selectors (for example `usagio rm codex:me@x.com`). An unqualified selector that matches accounts in more than one provider, such as the same email on Claude and Codex, is refused with a prompt to qualify it with a provider prefix instead of removing one of them.

## [1.0.8] - 2026-10-31

### Fixed

- Rank locked accounts by earliest unlock even when active. Menu and CLI now share their ordering comparator; selecting an account no longer changes its position.
- When every account is blocked, prepare the account with the earliest known unlock even after a manual selection. Confirmed usage locks end the manual hold; cooldown, credits handling, and evidence checks remain in force.
- Replace tests that preserved active-account ordering exceptions and cover manual picks at a confirmed lock.

## [1.0.7] - 2026-10-31

### Fixed

- Start the shared Codex daemon through a one-shot macOS launchd job during account handoff. Directly starting it from Usagio could attribute Codex tools' privacy requests to Usagio, including protected-folder access. The job preserves the selected Codex home, reports launcher failures, times out, and unloads after use. Existing processes need a restart through the fixed launch path; upgrading Usagio alone does not change their privacy attribution.

## [1.0.6] - 2026-10-31

### Fixed

- Refresh Claude plan names for all saved accounts, including inactive accounts and accounts with locked usage. Two profiles refresh after each normal polling cycle; manual Refresh checks every eligible profile. Successful checks repeat after 30 minutes; failed requests retry after five minutes, with the schedule preserved across restarts.
- Prefer Anthropic’s explicit plan name, such as “Ultra,” over cached tier labels such as “Max 20x.” Polling, capture, and login renewal preserve fresh identity metadata.
- Reject stale or mismatched profile responses without changing credentials, cached usage, or the active login. A plan downgrade clears a display name that belongs to the old tier.

## [1.0.5] - 2026-10-31

- Show 🎁 in the menu bar when any account has a reset and beside each account with one.
- Use short reset labels: “🎁 1 reset banked” and “🎁 1 reset ready”. Claude ready resets open an account-specific confirmation before claiming; Codex resets remain informational.
- Show usable credits as a single amount, or 0 when unavailable. Keep explicit zero-credit rows for both Claude and Codex; omit past spending and spending caps from the menu.
- Keep weekly forecasts consistent when the rate is unknown, shorten forecasts to “Weekly · 44% · ~3h 37m”, and remove the redundant Active submenu row.

## [1.0.4] - 2026-10-31

- Remove the Classic auto-swap engine, its settings toggle and environment override; old saved engine settings are ignored.
- Exclude locked accounts from the automatic At risk tray ranking. Explicit provider pins retain lock countdowns.
- Group new-account sign-in under a provider submenu matching Capture current login.

## [1.0.3] - 2026-10-31

- Replace prolonged Codex draining on Unix with a bounded restart completed in the same switch operation.
- Recognize exited, unreaped daemon processes so they cannot block credential handoff.
- Add zombie-process regression coverage and verify active-turn restart, selected identity, and session resume with an isolated Codex daemon.

## [1.0.2] - 2026-10-31

### Fixed

- Saved credentials are matched to their account before adoption. A stale active-account marker can no longer overwrite another account's saved login.
- Claude and Codex share refresh serialization and persistence rules. Complete rotated credentials are saved together, active-client grants are left to the vendor, and lock failures defer refresh instead of risking token reuse.
- Delayed Codex usage and plan responses cannot overwrite a newer login or usage observation.
- Codex switches drain the shared daemon before changing credentials, then restart it and verify the selected account. Pending handoffs recover across usagio restarts and preserve autoswap protection against immediately returning to an exhausted account.
- Active Codex login renewals wait separately from the old credentials until handoff. Selecting the already-loaded account preserves running work.

- Token diagnostics use one-way fingerprints instead of logging token prefixes.

### Added

- Codex browser login and renewal through the shared sign-in flow.
- Provider-qualified selectors: `codex:email` and `claude:email`.
- Codex `start` and `continue`; continue uses `codex resume --last`. Launch waits for a queued handoff to finish.

### Compatibility

Codex switching supports its default file credential store and the shared daemon control protocol tested with Codex 0.166.0. Other configured credential stores are rejected before draining or writing. Sessions owned by a separate embedded app-server cannot be transferred by restarting the shared daemon. Previously overwritten credentials require renewing that account's login; this release prevents further cross-account overwrites but cannot reconstruct lost tokens.


## [1.0.1] - 2026-10-31

### Changed
- **Codex locks come from Codex itself.** usagio used to treat an account as
  locked once a window reached 99.5%. For Codex it now uses OpenAI's own flag:
  a limited account reads locked even below 100%, and one Codex still allows
  isn't treated as locked (it shows 99%), so auto-swap no longer leaves it
  early. Claude still uses the percentage; its API has no equivalent flag yet.

### Added
- **Codex limit resets show in the menu.** When Codex banks a rate-limit reset
  for an account, its submenu shows "🎁 Reset available" (or "banked" until it
  would apply). Claiming stays in Codex: usagio doesn't know Codex's claim
  endpoint, so there's no Claim button and no notification yet.
- **usagio logs API fields that start carrying data.** A few usage fields from
  Anthropic and OpenAI are always empty today (Claude's `locked_reason` and
  dollar limits, Codex's `spend_control` and extra rate limits). The first time
  one comes back with a value, `usagio.log` gets an `api-watch:` line, so we
  can decide from real data whether to use it.

## [1.0.0] - 2026-10-31

### Added
- **Your plan shows under Anthropic's own name.** Claude accounts on the new
  Ultra plan show "Plan · Ultra" instead of "Max 20x". The name comes from
  Anthropic, so future renames show up without an update.

### Changed
- **Accounts with only a weekly limit show one number.** Claude Ultra and
  Codex have no 5-hour session window, so their row shows "66%" instead of
  "— / 66%". The tooltip and submenu no longer mention the missing session.
- **Shorter weekly forecast row.** It reads "Weekly · 66% · empty in ~3h" or
  "Weekly · 66% · lasts to reset", and fits the submenu.
- **Cleaner credits row.** "Credits · $12.34 / $50 used", and once the cap is
  hit "Credits · $1,000 limit reached". Codex credit balances show two
  decimals ("636.49" rather than "636.4935245000").

### Fixed
- **The weekly forecast no longer calls a window safe when it runs out first.**
  An account set to run out in under an hour, with its reset days away, read
  "empty in ~59m · safe for this cycle". It now reads "empty in ~59m".

## [0.12.3] - 2026-10-29

### Fixed
- **The menu bar shows credits left when the active account runs on
  credits.** Once an account's plan limit was used up but usage credits were
  still paying for requests, its row in the menu showed the credits left, but
  the menu bar still showed a lock and the countdown to the reset. The menu
  bar now shows the same credits figure (e.g. "$627 credits"), and goes back
  to the countdown once the credits run out or hit their cap.

## [0.12.2] - 2026-10-26

### Fixed
- **A "too many requests" reply no longer swaps you off a healthy account.**
  When usagio's own usage check got a 429 near the trigger, it treated that
  as "the account is at its limit" and switched — twice in one afternoon,
  both times on readings that were 31 seconds old and well under the
  trigger. A 429 now just means "no new reading": usagio keeps the account,
  and if it stays blind near the trigger for more than two minutes it
  assumes the worst plausible pace and moves to an account it has just
  checked, before the limit is reached.
- **Auto-swap no longer leaves you stuck on an account that's at 100%.** If
  the account you're on is out of room and another account has room,
  usagio switches right away — even if it switched recently, even if the
  other account's last reading is a few minutes old. Before, it could sit on
  a full account for minutes while a roomy one was available, until you
  switched by hand.
- **It picks the account that lasts longest, not the one that resets
  soonest.** Targets are now judged by how many minutes of use they have
  left at your pace, across both the 5-hour and the weekly limit. An account
  3 points from the trigger is no longer chosen over one with room just
  because its weekly reset is a few hours sooner.
- **No more ping-pong near the limit.** An account you were moved off is not
  moved back to in the same limit period, two nearly-full accounts no longer
  trade places, and the last few points are used in an orderly way: usagio
  rides the current account to 99%, moves once to an account with real room
  left, and only then uses up the rest.

### Changed
- **The menu bar shows the limit that runs out first.** The tray percentage
  used to be the 5-hour limit even when the weekly limit was about to run
  out. It now shows whichever limit will block first, with a `w` for weekly:
  **96%w**. The tooltip says which limit binds and when it would run out at
  your current pace. Codex, which has no 5-hour limit, shows its weekly one
  (`1%w`).
- Near the trigger, usagio checks usage once a minute instead of every 30
  seconds, and backs off for at most 2 minutes after a 429 there — the
  30-second checks were what drew the 429s. It never re-checks an account
  that's at 100% until its limit resets.
- Manual switches work as before: an account you pick stays until it reaches
  the trigger (on a real reading), and one you pick at or over the trigger
  stays until it's used up. A hand-picked account that's used up is still
  left for one with room, and never swapped away just to wait for a reset.
- Swap decisions are now written to `decisions.YYYY-MM.ndjson` next to the
  usage history (and the usage history records every check, including
  Codex accounts), so a bad switch can be replayed and explained.

### Rollback
If the new auto-swap misbehaves for you, switch back to the previous one:
**Settings ▸ Auto-swap ▸ Classic engine (before 0.12.2)**. It takes effect on
the next check, no restart needed, and your manual picks carry over. For
`usagio watch` you can also set `USAGIO_AUTOSWAP_ENGINE=v1`. The classic
engine will be removed in the next release.

## [0.12.1] - 2026-10-25

### Fixed
- **Auto-swap gets the next account ready again after a manual switch.** If
  you switched by hand to an account that was already at its limit, usagio
  kept treating it as "your pick" even after its limit reset and it was used
  up again. When every account was then out of room, it stayed put instead of
  moving to the account that resets soonest, so the swap only happened once
  that account's reset had already passed. The hold on a hand-picked account
  now ends once its limit resets.

## [0.12.0] - 2026-10-23

### Added
- **Auto-swap can fall back to usage credits.** New setting: **Settings ▸
  Auto-swap ▸ Use credits when every plan is used up** (off by default — it
  spends real money). When it's on and every account's plan usage is used
  up, usagio switches to the account with the most usage credits left to
  spend instead of leaving you stuck. Plan usage always comes first: an
  account with plan room left is picked over any credits, and usagio moves
  off credits as soon as a plan account frees up.
- **An account running on credits shows what's left to spend.** A locked
  account that can still work on usage credits now shows e.g.
  **$627 credits** in the menu instead of a red unlock countdown, and its
  submenu reads *Weekly locked · unlocks in 4d 4h · using credits*. "Left to
  spend" is the smaller of your wallet balance and what's left under your
  monthly cap.

### Changed
- While you're working on credits, usagio no longer switches you to another
  locked account just to be ready for its reset, and no longer sends the
  "no better target" notification.
- Money amounts use thousands separators ($1,000.00).

## [0.11.1] - 2026-10-23

### Fixed
- **Credits now show your real usage-credit balance.** A Claude account with
  usage credits turned on showed only the monthly spend cap (e.g.
  *"Credits · $0.00 used of $100.00"*), never the money in the wallet:
  Anthropic's usage endpoint reports the balance as empty. usagio now reads it
  from the same place Claude Code does, and the row leads with it:
  **Credits · $903.35 left · $54.63 used of $100.00**. If a balance read
  fails, the last known balance stays rather than disappearing.
- The fallback spend figure (used when the usage response carries no `spend`
  block) now parses the decimal value Anthropic actually sends.

## [0.11.0] - 2026-10-15

### Added
- **usagio now shows — and lets you claim — a banked usage-limit reset.**
  When Anthropic grants your account a one-shot limit reset (the kind handed
  out with a launch or referral promo), the account's submenu shows a
  **🎁 Reset available · claim below** row, and a **Claim reset…** action
  spends it. A reset that's banked for later (usable only once you're actually
  limited) shows as **🎁 Reset banked · usable once you're limited** with its
  expiry, and no claim button until it can be spent. Claiming is always
  manual — usagio never spends a one-shot reset on its own.
- **A notification the moment a reset lands.** You get a *"🎁 You got a
  usage-limit reset!"* banner the first time a grant appears, and a separate
  *"You're out of usage — claim your banked reset now"* alert when you're
  blocked and a reset is ready to spend. Each fires once per grant.

## [0.10.5] - 2026-10-14

### Changed
- **An auto-swap uses up the account that resets soonest, even if it's
  close to the trigger.** When the active account has to be left, an account
  within 5 points of the trigger (e.g. 94% with a 95% trigger) is now a
  target if its weekly window resets soonest, instead of being skipped for a
  roomier account that resets later. Its last points no longer expire unused.
  Such an account is still never a proactive flip-back target.

## [0.10.4] - 2026-10-04

### Fixed
- **A manual switch really sticks until the trigger.** A usage-check 429
  ("too many requests") near the trigger no longer moves you off an account
  you picked by hand; only a real reading at the trigger does. Before, a
  pick at 93% (95% trigger) flipped away on the first 429, and again a
  second after picking it back.
- **A manual switch to an account already at the trigger holds even if its
  last reading was stale.** Whether a pick holds until exhausted is now
  settled by the first reading after the switch, not a cached one that may
  be minutes old, so a pick read at 93% that was really at 96% no longer
  auto-swaps away.

## [0.10.3] - 2026-10-03

### Fixed
- **A manual switch sticks until the trigger.** Switching by hand to an
  account under the trigger no longer flips back to another account (e.g.
  one with a sooner weekly reset) five minutes later; it stays until it
  reaches the trigger, then auto-swaps as usual. A switch to an account
  already at/over the trigger still stays until it's exhausted.

## [0.10.2] - 2026-10-03

### Added
- **Add an account by signing in from usagio.** **Sign in to a new Claude
  account…** (above "Capture current login") opens usagio's own sign-in
  window on a blank session; sign in as the new account (email code, then
  Authorize) and it's added — without switching to it, and without logging
  out of `claude` first. Its sign-in is remembered, so later renewals are one
  click. From a terminal: `usagio login` (uses your browser). Capturing a
  `claude` login still works as before.

## [0.10.1] - 2026-10-03

### Fixed
- **Paste works in the sign-in window.** ⌘V (and ⌘C/⌘X/⌘A/⌘Z) did nothing
  in "Renew login…", so the emailed code had to be typed by hand.

### Removed
- **"Launch client" in the account menu.** It never opened anything from the
  menu bar. `usagio start` / `usagio continue` still launch `claude` from a
  terminal.

## [0.10.0] - 2026-10-03

### Added
- **Renew a login from usagio.** When an account's login is about to expire,
  its row shows `renew · 2d` and you get one notification; an expired one
  shows `⚠ renew`. **Renew login…** opens usagio's own small sign-in window
  for that account, which keeps that account's claude.ai session separate
  from your browser, so it's usually one **Authorize** click. The new login
  is saved for that account, never changes which account is active, and goes
  live immediately if the account is the active one. From a terminal:
  `usagio renew <email>` (opens your browser). Built as one login engine for
  every provider; Claude is the first.

### Fixed
- **No more false "login expires in N days" in Claude.** usagio now records
  the refresh token's real expiry on every refresh, so the login Claude Code
  sees after a switch carries the right date.
- **No more false "re-login required".** Two refreshes of the same account
  could race and the loser flagged a healthy account as needing a re-login.
  Refreshes are now serialized and the second one reuses the first's result.
- **A Free account shows "Free"**, not a re-login warning.

## [0.9.0] - 2026-10-02

### Added
- **Account details show what the provider itself reports beyond your
  limits**, and only when there's something to show:
  - Credits / extra-usage spend, e.g. "Credits · $12.34 used of $50.00",
    "Credits · 120 left" (Codex credits), or "Credits · limit reached".
  - Where this week's usage went, when it's split across more than one
    product, e.g. "This week · Claude Code 82% · Chats 18%".
  - Per-model weekly limits once they're in use, e.g. "Fable 7d · 42% ·
    resets in 2d 3h".

  These are the provider's own numbers, never estimates. A provider that
  changes or drops these fields never breaks the usage reading itself.

## [0.8.9] - 2026-10-01

### Fixed
- **A manual switch under your threshold auto-swaps as usual.** In 0.8.8 any
  manual switch held, so an account picked at 79% rode past the threshold and
  sat at 99% without swapping. Now only a switch to an account already at or
  over the threshold holds (you're acking it's over); it still swaps off once
  it is exhausted (100%).
- **A lapsed account's menu is one line.** An account with no subscription
  now shows just `No subscription · Free plan` instead of two extra lines
  about paused checks.

## [0.8.8] - 2026-10-01

### Fixed
- **Switching to an account yourself sticks.** Picking an account past your
  auto-swap threshold from the menu used to get undone within a second, and
  `usagio switch <acct>` got undone at the next poll. A manual switch (menu or
  CLI) is now recorded in `state.json`, and auto-swap stays on that account
  until it is exhausted or its subscription lapses, or you pick another.
- **Auto-swap no longer thrashes around an account near the trigger.** An
  account within 5 points of the trigger was still a valid swap target, but a
  single 429 there counts as reaching the trigger — so auto-swap kept flipping
  back to it and getting forced out again (about 30 swaps in 3 hours around an
  account at 82–85% of an 85% trigger). Targets must now be more than 5 points
  under the trigger; the active account still rides up to it.
- **No "Where is use_default?" dialog after an upgrade.** Right after `brew
  upgrade`, macOS didn't know the new usagio.app yet, so notification setup
  failed and fell back to a placeholder app. usagio now registers its own
  bundle first.
- **`usagio switch` names the matches for an ambiguous prefix.** `usagio switch
  dev` with several `dev…` accounts said "no account matches" instead of
  listing them.
- **Codex accounts auto-swap too.** Every switchable provider now runs
  through the same swap logic as Claude: swap at the trigger, on a 429 near
  it, fresh-reading checks on targets, cooldown only on optional swaps. Each
  provider has its own cooldown, no-return window and poll backoff, so one
  provider's 429 never slows another's polling.
- **Codex polling follows the same request budget rules as Claude.** The
  active account is fetched on its cadence tier, inactive accounts at most
  every 10 minutes with their own failure backoff, and a 429 on the active
  account pauses that provider's other fetches for the cycle. Previously
  every Codex account was fetched on every wake.
- **No more staying on a full account when everything else is nearly full.**
  If every other account is past the trigger, auto-swap moves to the one with
  the most room left (at least 5 points more than the active one) instead of
  staying put.
- **`usagio watch` behaves exactly like the menu-bar app.** It now runs the
  same loop: it uses the trigger and auto-swap setting from the menu
  (`--trigger` still overrides), wakes right after usage resets, and notices
  the machine waking from sleep. It used to ignore the menu settings, miss
  most resets, and stay blind for up to 20 minutes after a resume.

## [0.8.7] - 2026-10-01

### Fixed
- **No more running out after a 429 near the limit.** One HTTP 429 from the
  usage endpoint on the active account at 93% (trigger 95%) used to stretch the
  poll interval from 30s to 6 minutes and wait for a second 429 before
  swapping, so the account ran out unobserved. Now a 429 on the active account
  within 5 points of the trigger counts as reaching it and swaps immediately,
  and a 429 backoff doubles the current interval (30s → 60s) instead of
  jumping to twice the base interval. A switch also restarts the backoff from
  30s rather than from the base interval.
- **Leaving an account at its limit is never delayed.** The 5-minute swap
  cooldown now only applies to optional swaps (flip-backs and all-blocked
  preparation). It used to hold you on a just-landed account even after it
  hit the trigger.
- **Swap targets use the full allowance up to your trigger.** An account is a
  target while its session and weekly are both under your trigger, instead of
  a fixed 85% session cap that ignored the trigger you set (it stranded the
  last ~10% of every session, and with a trigger under 85% it could pick an
  account already past it).
- **Swap targets must have a current reading.** A target last read more than
  two minutes ago is re-checked right before the swap and skipped if it's now
  at the trigger. If the re-check fails, an urgent swap only uses it when its
  last reading had at least 10 points of room. An account usagio moved you off
  isn't returned to until a reading taken after leaving it says it has room,
  and accounts excluded only for stale data are re-checked when the active
  account needs to be left, even while it's being rate-limited.
- The active account is polled even if it was flagged for re-login, so its
  reading (and auto-swap) no longer freezes after you switch to it manually.
- Account details no longer make a healthy limit look locked. A locked window
  reads "Session locked · unlocks in 28m" in red (matching the red countdown
  on the account row); a healthy one reads "Weekly renews in 6d 22h". Detail
  lines are plain text and no longer highlight on hover.
- Every provider's header in the menu is now the same plain label row with
  its icon. A provider used to turn into a dropdown (and lose its icon)
  whenever its active account was blocked or an environment override was set;
  the env-override notice now shows inline in the header instead.

### Removed
- Dollar cost estimates: the "~$X this cycle (est)" menu row,
  `usagio report --verdict` and `usagio report --pricing`. No provider reports
  what a subscription's usage costs, so these multiplied the usage percentage
  by a guessed token cap and API list prices — numbers that looked precise but
  weren't.

## [0.8.6] - 2026-09-28

### Added
- Accounts whose subscription has lapsed are now detected and shown, for every
  provider. A lapsed account's row shows a red "-" instead of a stale reset
  countdown, its submenu says "No subscription · Free plan" instead of old
  usage and cost, "Switch to this account" and "Launch client" are hidden, it
  always sorts to the bottom (alphabetically), and you get a notification when
  a plan lapses or comes back. `usagio list` shows the same.
- The account submenu shows the plan when known (Max 20x, Pro, Plus, …).

### Fixed
- A lapsed account no longer calls the usage endpoint every cycle. Those calls
  only returned 403/429 and spent the request budget the other accounts need.
  It now gets a plan check every 30 minutes (or on `usagio list --refresh`)
  and resumes normal polling as soon as a plan is back.
- Auto-swap never picks a lapsed account, and moves off the active account if
  its plan lapses.

## [0.8.5] - 2026-09-27

### Fixed
- A rate-limited (HTTP 429) or failing inactive account no longer slows
  polling for every account. Only the active account's 429 backs off the poll
  loop; an inactive account that fails now backs off on its own. Previously
  one idle account's 429s pushed polling to every 20 minutes, so the active
  account could run out between checks without swapping.
- Inactive accounts are checked at most every 10 minutes instead of speeding
  up as they near the trigger — only the active account is burning usage, so
  the request budget now goes to it first, and a 429 on the active account
  pauses inactive checks for that cycle.
- Switching accounts (from the menu, an auto-swap, or a new login) now
  refreshes the new active account right away instead of waiting out the
  previous account's backoff.
- `usagio list` now orders accounts exactly like the menu bar: locked accounts
  sink below usable ones and are ordered by when they unlock, the active
  account stays in normal rotation, and everything else orders by soonest
  weekly reset.

## [0.8.4] - 2026-09-27

### Fixed
- Locked accounts are now ordered by when they next become usable. They still
  sink below usable accounts, but among themselves they were ordered by weekly
  reset, so an account that was only session-locked (usable again in a couple
  of hours) could sit below accounts locked for days. Usable accounts still
  order by soonest weekly reset.

## [0.8.3] - 2026-09-26

### Fixed
- Menu text no longer renders random letters in bold. Regular rows (account
  emails, countdowns, Settings, Capture current login) could draw individual
  glyphs at the bold weight, because the menu renderer (muri) leaked the bold
  font-variation state of a previously drawn glyph into the next one. Fixed
  upstream in muri 0.14.7; usagio now requires it.

## [0.8.2] - 2026-09-26

### Fixed
- Manual account switching now allows quota-blocked accounts.
- When every usable login is quota-blocked, auto-switch prepares the account
  whose exhausted limits clear first. The lock/countdown remains until a
  successful usage refresh confirms capacity.
- All-blocked preparation preserves manual selections and retains the
  existing cooldown and no-return protections. The prepared account appears
  first through the existing active-account ordering.

## [0.8.1] - 2026-09-26

### Fixed
- Codex usage is classified by the reported window duration. Weekly-only
  accounts now show their quota under Weekly and Session as not reported.
  Exact server reset timestamps are preferred when available.
- Exhausted accounts no longer show a misleading 0% session value in the
  menu bar. The title counts down to the selected provider's earliest usable
  account, with the account and reset time in the menu and tooltip.
- When both session and weekly limits are exhausted, availability waits for
  the later reset. Expired readings show a pending-refresh state until the
  server confirms renewed capacity.
- Reset boundaries bypass the usage-cache fetch floor so auto-swap can move
  to a recovered account after a successful refresh. Stale pre-reset usage
  cannot qualify an account as a switch target.

## [0.8.0] - 2026-09-23

### Fixed
- **Auto-swap now fires even when the usage API 429s the active account.**
  Post-v0.7.3 field report: with the tenant-wide 429 storm on the active
  account, the cache stayed pinned at the last successful reading (e.g. 94%
  session) while real usage climbed past the 95% trigger — auto-swap silently
  never fired, forcing a manual switch. Root cause: `usage 429 → keeping
  cache` treated a 429 as "no news" instead of the strong signal it is when
  the account was already inside the ramp.

### Added
- **Escalation on repeated 429s.** A per-account (ephemeral, in-memory) counter
  tracks consecutive `/oauth/usage` 429s. When the ACTIVE account hits ≥2 in a
  row with its cached max_pct already inside the TIGHT band (within 5 pts of
  trigger) and its last successful fetch was within 5 min, the auto-swap fire
  decision treats the account as `max(cached_max_pct, trigger)` — so
  `evaluate_swap` fires on the next cycle. Scoped to the boolean fire only;
  candidate ranking still reads raw cached values (no accidental target
  corruption). Counter resets on any successful fetch, on any non-429 error,
  and on switch-away.
- **Smart cadence via burn-rate projection.** After each successful active
  fetch, `usage_log::pace`-style burn rate (via the existing
  `burn_rate::estimate` weighted regression with `MIN_SAMPLES=6` and
  `CONFIDENCE_FLOOR=0.5`) projects each window (session/weekly separately)
  forward by `max(tier_floor, current_loop_interval)`. If EITHER projection
  crosses trigger, tighten the account's fetch floor one tier. Projection can
  only tighten, never relax. Guards against reset-boundary and low-confidence
  noise — falls back to the static ramp when the estimate isn't trustworthy.

## [0.7.3] - 2026-09-22

### Fixed
- **Menu no longer freezes on a stale sub-trigger percentage after a usage-API
  429.** The v0.5.x binary WARNING band polled every account 30s whenever any
  was between 80–95% of the swap trigger — with ~6 accounts that's 720 req/hr
  against `/api/oauth/usage`, and Anthropic 429s. The 429 loop pinned an
  account's cached usage below the trigger, so auto-swap never fired and
  Claude Code hit session-expired mid-session.
- The cadence is now a 4-tier ramp keyed to distance from your configured
  trigger (works the same at 70 / 95 / 98): **180s** comfortable, **120s**
  within 20 pts, **60s** within 10 pts, **30s** within 5 pts, **30s**
  backstop at/above trigger. And a per-account fetch floor uses the same
  ramp as a hard ceiling: even when the global loop wakes tight (because
  another account is near trigger), an account whose own tier is
  MIDDLE/RELAXED/BASE only calls the usage endpoint on its own tier
  cadence. One near-trigger account can no longer drag every other account
  into the 429 zone.

## [0.7.2] - 2026-09-17

### Fixed
- **Auto-pick no longer lands you on an account that's already past the swap
  target.** `usagio switch` (no argument) and the menu's "Now" item shared a
  picker that only skipped fully-maxed (100%) accounts, so an account sitting at
  e.g. 99% weekly could still be chosen — the very state auto-swap moves *away*
  from. Auto-pick now prefers accounts below the swap trigger, and only falls
  back to the least-full still-usable account when every account is already past
  target (and says so). Manual switch and background auto-swap now use the same
  target semantics.

### Added
- **A stuck account now tells you why.** When the OAuth endpoint permanently
  rejects an account's refresh token (`invalid_grant`), the menu row shows
  `⚠ re-login` (red) instead of a misleading `-% / -%` placeholder, and the
  account's submenu spells out the fix (`log in with claude, then usagio
  capture`). A refresh error shows `⚠ error` with the detail in the submenu.
- **You get notified when an account needs re-login** — once, on the transition
  into the stuck state during a background poll, and again in the "Usage
  refreshed" toast if any account still needs re-login after a manual refresh.
  Previously an account could silently freeze with stale numbers for days.

## [0.7.1] - 2026-09-13

### Fixed
- **macOS popup now dismisses immediately on a Space switch** (muri 0.14.6, #69).
  The dismiss notification (Space change / native menu opening / resign-active)
  arrives with no `NSEvent`, so the popup's modal event pump didn't drain it until
  the next real input — leaving the menu on-screen after a three-finger swipe.
  muri now posts a wake event so the dismiss applies at once.

## [0.7.0] - 2026-09-13

### Changed
- **macOS menu now renders as native-style glass.** The live tray popup hosts an
  `NSVisualEffectView` backdrop blur (no Screen Recording permission) with muri
  painting a low-alpha cool-charcoal tint on top, so the desktop behind the menu
  is *blurred* (like a native `NSMenu`/Time Machine popup) instead of readable,
  while the rows/text stay crisp. Fill and blur were tuned on-device against a
  live Time Machine menu (screenshots don't capture the compositor blur — phone
  photos were used). Dark fill `rgba(28,32,44,0.16)`, light unchanged.
- **Active account is now marked in the accent color** (plus bold). At 13pt
  through the glass, bold alone was too subtle to read as "active", so the active
  account's name renders in the system accent color.
- **Cursor shows the arrow** (not the I-beam) over the popup, including a
  stationary open (muri activates while the menu is open so its cursor wins).

### Fixed
- **Usage no longer goes stale while an account is locked.** All accounts refresh
  at startup and at least every 12h (not only when a window unlocks), and a manual
  refresh (`usagio list --refresh` or the menu) always runs — fixing accounts that
  showed locked/100% after the real limit had already reset.
- **Locked-account flyout de-cluttered.** When the weekly window is maxed, the
  redundant "Session resets in X" and burn-rate "empty in ~0m" lines are dropped.

## [0.6.3] - 2026-09-11

### Changed
- **muri 0.12.0 — live macOS menu now matches a native Tahoe `NSMenu`.** A batch
  of OEM-fidelity fixes, all measured against a real `NSMenu` on macOS 26
  (Tahoe): the active row renders **bold** (variable system-font `wght`-axis
  instancing), letters are no longer over-tightened (native SF tracking), the
  popup corner radius is version-aware (**12pt** on Tahoe, ~6pt earlier), row
  pitch is read from AppKit's own `NSMenu.size` (24pt), the backdrop follows the
  OS material (**Liquid Glass** on Tahoe, vibrancy earlier), the popup **dismisses
  on a Space switch**, and the pointer shows the **arrow** cursor instead of the
  I-beam. usagio drove all of these upstream with same-machine measurements.

### Changed
- **macOS tray menu migrated to muri's native API (muri 0.11).** usagio builds
  one generic, `Send` menu tree and renders it to a native `muri::Menu` on each
  platform's UI thread — off the frozen `muda-compat` facade and onto the native
  styling API (bold, per-severity value colors, leading icons, forced/host
  themes). The same native menu feeds both the live `muri::Tray` and the
  offscreen renderer, so a captured PNG matches what the menu bar draws.
- **OEM fidelity pass (native look), verified against a real NSMenu reference.**
  Bold now renders only on the active account row (muri #56/#63); the live menu
  uses the real SF menu font with native tracking (#57) and native row pitch
  (#63); and the live macOS popup now shows the `NSVisualEffectView`
  `Material::Menu` vibrancy instead of a flat ~0.80-alpha fill masking it
  (muri #64). The popup also pins a 300pt minimum width so the dense
  account/`S% / W%` rows are no longer cramped.

### Added
- **Per-window value colors.** Each account row tints its session and weekly
  percentages independently — amber at 80–89%, red at 90%+ — so a hot weekly
  window stands out even while the session window is healthy.
- **Agent-aware tray icon.** The status item can show an "at risk" indicator by
  default, or a specific registered agent (Claude / Codex), selectable in
  Settings.
- **Headless screenshot rendering.** `usagio __render_shot <theme> <out.png>
  <scale>` rasterizes the top-level menu for the current `state.json` via muri's
  offscreen renderer (muri #59) — no display, tray, or accessibility needed. The
  website screenshot pipeline now uses it for deterministic, real per-fixture
  captures on all three OSes.

## [0.6.2] - 2026-09-11

The OEM-fidelity release: usagio's tray menu now renders through muri 0.11's **native API** and matches a real NSMenu.

### Look & feel (macOS)
- **Native OEM menu**, verified against a real Time Machine NSMenu reference: **bold only on the active account row**, the real **SF menu font** with native tracking, native row pitch, and the live popup now shows the **`Material::Menu` vibrancy** instead of a flat gray fill (muri #64).
- **300pt minimum width** so the dense account / `S% / W%` rows aren't cramped.
- **Per-window value colors** — session and weekly percentages tint independently: **amber at 80–89%, red at 90%+**.

### Features
- **Agent-aware tray icon** — show an "at risk" indicator or a specific registered agent (Claude / Codex), selectable in Settings.
- **Headless screenshot pipeline** — `usagio __render_shot <theme>` rasterizes the menu with no display/tray/accessibility (muri #59); the website's 3-OS screenshots are now deterministic real renders.

### Also in this line (0.6.1)
- **Codex end-to-end** (capture / list / usage parsing) and the CLI mirrors the menu.
- **Robust poll loop** — skips refreshing locked-until-reset accounts (fixes a 429 storm that showed stale usage) and is suspend-aware across sleep/battery-out.
- muri **caret-pin** so a stale lockfile can't hold an old backend.

**Product guarantee unchanged:** usagio never mints a token for the *active* account — account switching always works.

**Full Changelog**: https://github.com/MattJackson/usagio/compare/v0.6.1...v0.6.2

## What's Changed
* muri 0.11: migrate off frozen muda-compat to native muri API (fixes live bold, agent icon+title) by @MattJackson in https://github.com/MattJackson/usagio/pull/25
* tray: agent-aware icon/% with 'at risk' default + Settings ▸ Tray Icon picker by @MattJackson in https://github.com/MattJackson/usagio/pull/22
* screenshots: headless render-to-PNG (muri #59) — fixes blank macOS CI captures, all OEM themes from one host by @MattJackson in https://github.com/MattJackson/usagio/pull/24
* Per-window value colors (session/weekly independent) + red@90 + muri 0.11.1 by @MattJackson in https://github.com/MattJackson/usagio/pull/26
* Promote 0.6.2 to qa: muri 0.11.3 native OEM look (bg vibrancy #64), 300pt width, per-window colors by @MattJackson in https://github.com/MattJackson/usagio/pull/27
* screenshots: headless __render_shot capture (fix Hero-screenshots pipeline) by @MattJackson in https://github.com/MattJackson/usagio/pull/28
* docs(screenshots): sync headless-pipeline docs into 0.6.2 by @MattJackson in https://github.com/MattJackson/usagio/pull/29
* changelog: document 0.6.1 and 0.6.2 (final for release) by @MattJackson in https://github.com/MattJackson/usagio/pull/30
* Release 0.6.2: muri 0.11 native OEM menu (bg vibrancy, per-window colors, 300pt width) + headless screenshots by @MattJackson in https://github.com/MattJackson/usagio/pull/31


**Full Changelog**: https://github.com/MattJackson/usagio/compare/v0.6.1...v0.6.2

## [0.6.1] - 2026-09-11

### Fixed
- **Codex works end-to-end** — capture, `list`, and usage parsing now handle the
  live `rate_limit`/`primary_window` response shape, and the CLI mirrors the
  menu's per-provider sections.
- **Poll loop is robust under lockout and sleep.** usagio skips refreshing an
  account that is locked until its reset (fixing a 429 storm that left the menu
  showing stale usage), and its bounded sleep is suspend-aware so a laptop that
  slept/among battery-out recovers its schedule instead of hanging.
- **Crate version drift** — muri is caret-pinned so a stale lockfile can't hold
  usagio on an old backend.

### Changed
- Tray menu backend on muri 0.10.7 (forced-OEM `--theme <os>` switcher for
  auditing all three looks from one host).

## [0.6.0] - 2026-09-10

### Changed
- **Windows/Linux tray menu now renders through [muri](https://crates.io/crates/muri)
  0.9.1's `muda-compat` facade** instead of muda/tray-icon. This is an internal
  backend swap only: the menu is feature- and pixel-identical to 0.5.23 — same
  layout, grouping, icons, and behavior. macOS is unchanged (its NSMenu styler
  still uses muda's `ns_menu()`). Surfaced and got two upstream muri fixes
  (`MenuId::new`, `compat::tray_icon::menu` re-export) landed in muri 0.9.4.

## [0.6.0-rc8] - 2026-09-10

### Changed
- chore(deps): bump muri 0.10.0 -> 0.10.1 (#15 docs+tests, no runtime change); qa(windows): drop post-open right-click that muri's dismiss closes the menu on
- chore(deps): bump muri 0.9.7 -> 0.10.0 (adds Icon::Svg rendering; additive, no usagio render change)

## [0.6.0-rc7] - 2026-09-10

### Changed
- chore(deps): bump muri 0.9.6 -> 0.9.7 (OS accent on Windows/Linux #14; rounds out OEM appearance)

## [0.6.0-rc6] - 2026-09-10

### Changed
- chore(deps): bump muri 0.9.5 -> 0.9.6 (native OS menu font #10; macOS native dismiss #11)

## [0.6.0-rc5] - 2026-09-10

### Changed
- menubar: pass \t through to muri (0.9.5 #12 two-column tab-stop) instead of inline ' · '; update strict_cfg lines

## [0.6.0-rc4] - 2026-09-10

### Changed
- chore(deps): bump muri 0.9.3 -> 0.9.4 (menu provider icons render #9; tray Drop cleanup; audit fixes)
- menubar(macos): render tray menu through muri, drop tray-icon/muda

## [0.6.0-rc3] - 2026-09-10

### Changed
- chore(deps): bump muri 0.9.2 -> 0.9.3 (text-title status item — unblocks macOS %; completes muri #8)

## [0.6.0-rc2] - 2026-09-10

### Changed
- chore(deps): bump muri 0.9.1 -> 0.9.2 (facade now installs a live tray + renders the icon; fixes muri #6/#7)

## [0.6.0-rc1] - 2026-09-10

### Changed
- chore: bump to 0.6.0 (muri muda-compat backend swap; feature-identical to 0.5.23)
- chore(deps): bump muri to 0.9.1 and drop muda-compat workarounds
- feat(win/linux): render tray menu via muri 0.9 muda-compat facade (0.6.0)

## [0.5.23] - 2026-09-10

### Fixed
- **Account switching never rotates the live CLI's refresh token.** usagio no
  longer POSTs `/token` for the *active* account on a switch or `token` command;
  it adopts the vendor CLI's current token instead. Single-use refresh tokens
  rotate server-side, so minting one for the account the real CLI is using would
  invalidate the CLI's own copy and force a re-login — breaking the "capture
  once, never re-login" guarantee.
- **A failed restore can no longer wipe your accounts.** "Restore…" moves the
  live `state.json` aside before writing the restored one; if that write failed,
  `state.json` was left missing and usagio read zero accounts on next load. The
  pre-restore state is now rolled back automatically on write failure (and if the
  rollback itself fails, the error names the backup file to recover from).
- **Corrupt/unreadable `state.json` no longer silently bypasses the
  overwrite-protection guard.** usagio now logs loudly when the guard (and rolling
  backup) is skipped, so an account-drop can't slip through unnoticed.
- **MCP context-ledger servers are fully cleaned up.** usagio now kills the
  server's whole process group, so wrapper commands (`npx`/`node`, `uvx`/`python`)
  don't leave orphaned child processes behind.

### Security
- **History files are created owner-only (0600).** Per-account usage history under
  `~/.config/usagio` no longer inherits a world-readable umask.

## [0.5.22] - 2026-09-09

### Changed
- **usagio's own icon now shows in the Windows/Linux tray** (previously it showed
  the active provider's icon, e.g. Claude's mark). The active account's provider
  icon now renders where it belongs — on the menu's group-header rows.
- **Provider icons on the Windows/Linux menu group headers.** The "Claude" /
  "Codex" group rows now carry the 16px provider icon (via muda `IconMenuItem`),
  matching what macOS already drew. macOS is unchanged.

## [0.5.21] - 2026-09-09

### Fixed
- **Windows tray tooltip now identifies usagio.** The tray icon's tooltip was
  the bare usage summary (e.g. "56% / 64%"), which doesn't tell you which app
  the icon belongs to. It now reads "usagio — 56% / 64%" (just "usagio" when
  there's no summary yet). macOS/Linux unaffected.

## [0.5.20] - 2026-09-09

### Fixed
- **Windows: no more console window / taskbar button.** usagio is a
  console-subsystem binary so its CLI subcommands can print to a terminal, but
  the `menubar` daemon was also handed a console window that surfaced as a
  taskbar button ("usagio - 1 running window") and a blank window. The menubar
  now hides its console at startup (`ShowWindow(GetConsoleWindow(), SW_HIDE)`),
  so on Windows usagio is a tray-only app — matching the macOS menu-bar and
  Linux tray experience. macOS/Linux unaffected.

## [0.5.19] - 2026-09-09

### Fixed
- **Windows: `usagio.exe` now launches.** The binary was dying at process load
  with `STATUS_ENTRYPOINT_NOT_FOUND` (0xC0000139) before `main` on every clean
  Windows box (and CI). Root cause: usagio imports ComCtl32 **v6**-only symbols
  (`SetWindowSubclass`, `RemoveWindowSubclass`, `DefSubclassProc`,
  `TaskDialogIndirect`, via `tray-icon`/`rfd`) but embedded no application
  manifest, so the loader bound the base `System32\comctl32.dll` (v5.82) which
  doesn't export them. A `build.rs` now embeds a manifest declaring a dependency
  on `Microsoft.Windows.Common-Controls` v6, so the loader activates ComCtl32 v6
  and the binary loads. macOS and Linux are unaffected. The CI Windows
  load-time smoke test (`usagio.exe --version`) is now blocking, so this can't
  regress.

## [0.5.18] - 2026-09-09

### Fixed
- **One account order everywhere.** The menu now uses a single, canonical
  account order on every surface and code path: providers alphabetical, then
  within a provider by soonest **weekly** reset first (so credits are used
  top-down and no weekly quota is left behind), with maxed-and-inactive
  accounts sunk to the bottom and headroom/email breaking ties. Previously the
  section list and the rendered order used two different sorts (one of them
  active-first), so the order could look inconsistent. The active account is no
  longer pinned to the top — it ranks on its own priority like every other
  account. (Session/5h reset is no longer part of the sort, so the list no
  longer reshuffles every few hours.)

### Changed (internal)
- Desktop notifications now route through a per-OS `Platform::notify` trait
  (native `notify-rust` on macOS/Linux, no-op on Windows) and `notify-rust` is
  excluded from the Windows build — it hard-linked a WinRT toast backend
  (`RoGetActivationFactory`) that isn't resolvable at load on clean Windows.
  macOS/Linux notifications are unchanged.

### Known issues
- **Windows: the binary still fails to launch** on Windows
  (`STATUS_ENTRYPOINT_NOT_FOUND` at process load). The WinRT toast link above is
  ruled out, as are `+crt-static` and `ProcessPrng`; root cause is still under
  investigation. macOS and Linux are unaffected and verified.

## [0.5.17] - 2026-09-09

Correctness + robustness round from a full-codebase audit (all findings
verified against the source; each fix design was refuted on two models before
landing).

### Fixed
- **Codex switch no longer forces a re-login on switch-back.** Switching Codex
  accounts now absorbs the outgoing account's on-disk token rotation *before*
  overwriting `~/.codex/auth.json` — the same guard the Claude path already had.
  Without it, a single-use refresh token the Codex CLI had rotated could be left
  stale and a later switch-back would write a dead token, dropping you into
  `codex login`. (The core "capture once, never re-login" guarantee, now upheld
  for Codex too.)
- **Auto-swap can't clobber a valid token via a race.** The inactive-account
  token-rotation mirror now runs under the same cross-process state lock a
  switch holds and re-checks identity inside it, so a concurrent `usagio switch`
  can never be interleaved to leave the keychain on one account and the identity
  on another.
- **Codex switch reports a half-applied switch honestly** instead of a bare
  "switch failed" when the vendor file was updated but recording it in
  state.json failed.
- **No needless swap off a healthy account.** `worth_returning_to` no longer
  treats an unknown weekly-reset as "infinitely far" and proactively swaps away
  from a working active account.
- **The menu-bar burn-rate row can't panic** on a non-positive "safe margin"
  value.
- **`state.json` writes are crash-durable** (the temp file and its directory are
  fsync'd around the atomic rename), so a crash right after a switch can't leave
  a truncated, unparseable state file.
- **The manual "Refresh usage now" action can't get stuck** if its worker thread
  panics (a drop-guard always clears the in-flight flag).

### Changed
- **Adaptive poll cadence no longer over-polls a maxed account with nowhere to
  go.** When the active account is at/above the swap trigger but there's no
  eligible account to switch to (a single-account user, or all others
  full/needs-relogin), the poll falls back to the base interval instead of the
  10-second backstop — the backstop is reserved for when a swap is actually
  actionable. Stops a stream of usage requests (and the HTTP 429s they cause)
  when there's nothing to catch.
- **The "Threshold alerts" menu label is derived from the actual threshold
  constants**, so it can never drift from the percentages that really fire.

## [0.5.16] - 2026-09-09

### Fixed
- **Hardened the keychain hang guard so it can't be defeated.** The native
  `security(1)` timeout now kills the whole process group on overrun (not just
  the direct child) and reaps cleanly on the error path, so a hung keychain call
  and any descendant can't wedge the poll thread. Re-enabled the real-keychain
  round-trip tests as genuine end-to-end coverage of the switch path.

## [0.5.15] - 2026-09-09

### Fixed
- **Keychain calls can no longer hang the app.** The `security(1)` hang guard
  wrapped every keychain call in `timeout(1)` — but macOS doesn't ship
  `timeout(1)` (it's GNU coreutils), so on a stock Mac the guard silently
  fell back to an *unguarded* call. Replaced with a native, dependency-free
  deadline (spawn + poll + kill) that behaves identically on every Mac, so a
  locked keychain after sleep can't stall account switching or auto-swap.

## [0.5.14] - 2026-09-09

### Fixed
- **Adaptive poll cadence is scoped to the active account.** An idle account
  already pinned at 100% used to hold the poll loop at its 10-second backstop
  indefinitely, hammering the usage endpoint into rate-limiting (HTTP 429) for
  no benefit — you never swap toward an account that's out of room. Cadence
  now tightens only as the account you're *actually using* approaches its
  limit. (Rolls up the 0.5.13 cadence change plus a formatting fix that had
  left CI red.)

## [0.5.12] - 2026-09-08

### Fixed
- **No more "Where is use_default?" dialog.** usagio registers its bundle id
  with the notification system, so the OS no longer tries to open a
  nonexistent app named "use_default" when a notification fires.

## [0.5.11] - 2026-09-08

### Changed
- **`usagio list` matches the menu order.** The CLI now sorts accounts by the
  same priority the menu bar uses (soonest weekly reset / most headroom first)
  instead of insertion order.

## [0.5.10] - 2026-09-08

### Added
- **Self-healing watchdog.** The poll loop watches its own file-descriptor use
  and keychain health, respawning the credential watcher (or restarting the
  app) before a resource leak or a wedged keychain can break switching.

## [0.5.9] - 2026-09-08

### Fixed
- **Fixed the file-descriptor leak that broke switching.** The credential
  watcher used a kqueue backend that held one open descriptor *per watched
  file* and descended `~/.claude` (whose `tasks/` and `plugins/` trees grow
  without bound), eventually exhausting the process's descriptors until every
  `security(1)` keychain call failed with EMFILE — silently breaking account
  switching, auto-swap, and refresh. Switched to the coalesced FSEvents
  backend (no per-file descriptor cost) and raised the descriptor ceiling.

## [0.5.8] - 2026-09-08

### Fixed
- **Codex `/login` is one-time again.** usagio no longer mints a token for the
  active Codex account — doing so rotated (and invalidated) Codex's single-use
  refresh token and forced a re-login. (Companion to the 0.5.5 Claude fix.)
- Stop printing `Unload failed: 5: Input/output error` during `usagio install`.

## [0.5.7] - 2026-09-08

### Changed
- **Account detail submenu redesigned for readability.** Dropped the emoji
  glyphs and the hard-to-read grey text in the per-account detail rows.

## [0.5.6] - 2026-09-08

### Fixed
- **Linux build runs on Ubuntu 22.04 LTS.** The release binary is now built on
  ubuntu-22.04 (glibc 2.35) rather than a newer image, so it runs on 22.04
  without a glibc-version error.

## [0.5.5] - 2026-09-08

### Fixed
- **Claude `/login` is one-time again.** usagio no longer mints a token for the
  active Claude account — doing so rotated (and invalidated) Claude Code's
  single-use refresh token, forcing recurring re-logins. Capturing an account
  once now keeps its login valid.

## [0.5.4] - 2026-09-08

### Fixed
- Defect batch across the menu bar, autostart, and release packaging.

## [0.5.3] - 2026-09-08

### Added
- **Compact menu rows.** Accounts render as compact rows grouped by provider,
  each with a per-account detail submenu.

### Fixed
- **macOS autostart actually starts.** The LaunchAgent is bootstrapped
  immediately after its plist is written, so the menu-bar app comes up on
  install instead of waiting for the next reboot.

## [0.5.2] - 2026-09-08

Robustness + hardening round: background-thread panic supervision, HTTP
timeouts on every provider call, several concurrency/state-merge fixes, and
a menu-UX pass grouping accounts into HR-separated blocks.

### Added
- **`poll_loop` panic supervisor.** The menu-bar background polling thread
  is now respawned automatically if it panics, instead of silently dying
  and leaving the app un-updating for the rest of the session.
- **fsnotify credential-watcher panic supervisor.** The credential-file
  watcher thread gets the same panic-catch-and-respawn treatment.

### Changed
- **HTTP read+write timeouts on all provider calls.** `ureq` requests for
  Claude usage, Claude OAuth, and Codex OAuth now carry explicit
  read/write timeouts, so a stalled proxy or unresponsive endpoint can no
  longer hang the poll thread indefinitely.
- **Shared `SwapGuard` for manual refresh.** `poll_loop` and
  `handle_refresh_now` now share the same `SwapGuard`, so a manual
  "Refresh usage now" click honors the same anti-thrash cooldown/no-return
  windows as the background poller.
- **Menu UX: account blocks separated by HR.** Accounts now render as
  visually distinct blocks separated by a horizontal rule, replacing the
  previous per-account single-line rows grouped by provider.
- **`usagio install` purges legacy System Events login items.** Previously
  only `uninstall` did this; brew-upgrade users could end up with a
  duplicate stale autostart entry.
- **`LinuxAutostart::restart()` quote-aware path splitting.** Paths
  containing spaces (e.g. `~/My Apps/usagio`) are now handled correctly.
- **`~/.config/usagio/` hardened to 0700.** Previously created at the
  process's default umask.
- **`usagio.log` opened at mode 0600.** Previously created at 0644 under
  default umask.

### Fixed
- **`refresh_usage_cache` merge no longer clobbers `needs_relogin`.** A
  concurrently-set `needs_relogin=true` flag could be overwritten back to
  `false` by an in-flight merge; the merge now preserves it.
- **`context_ledger::mcp::read_line_with_timeout` enforces a real
  wall-clock timeout**, regardless of whether the child process ever
  writes anything.

### Removed
- Dead `Provider::list_accounts` default implementation deleted.
- `main.rs::capture_current` deleted — Claude now shares
  `capture_current_generic` with every other provider. Stale doc-comment
  references to the removed path were cleaned up alongside it.

### Performance
- Four hot-path efficiency fixes from the post-0.5.1 audit: dropped a
  redundant `state.json` read+parse on every poll cycle and every
  credential fsnotify event (the computed `active_email_hint` was unused
  by the callee); skipped the `refresh_usage_cache` merge+save entirely
  when no account actually changed that cycle, avoiding a needless
  read-diff-backup-rotate-write; de-duplicated the per-account history-
  window filtering shared by `burn_rate` and `cost_tracking` in the menu
  rebuild; and throttled `cached_state()`'s `metadata()` stat call on the
  macOS main-thread 0.75s timer tick, matching the existing throttle
  already applied to `maybe_relaunch_after_upgrade`'s `canonicalize()`
  call.

## [0.5.1] - 2026-09-08

Audit-fix + UX round following the v0.5.0 release: a menu-bar readability
pass and a batch of robustness/concurrency/efficiency fixes from the
post-release codeaudit.

### Changed
- **Per-provider menu grouping.** The main menu now groups accounts by
  provider with an `NSMenuItem.separatorItem` between sections, instead of
  one flat undifferentiated list.
- **Version row right-aligned; dropped the `S`/`W` prefix.** The Quit-row
  version string is right-aligned via a tab-stop paragraph style, and no
  longer prefixes itself with the redundant `S`/`W` status letters.

### Fixed
- **`use_default` install-dialog fix.** The install flow's default-app
  prompt now routes through `lsregister` instead of the path that could
  leave macOS pointing at a stale/duplicate `usagio.app` registration.
- **concurrency-01 [lock].** Closed a lock-ordering/hold gap in the state
  lock usage the audit flagged as a potential deadlock/race window.
- **robustness-01 [HIGH]: `security(1)` calls could hang forever.**
  `real_get`/`real_set`/`real_delete` in `src/platform/macos.rs` now wrap
  every `security` invocation in `timeout(1) 5` — a locked keychain or an
  unattended SecurityAgent dialog previously hung the poll thread
  indefinitely; it now surfaces as a `keychain_read_timeout` /
  `keychain_write_timeout` / `keychain_delete_timeout` log event and a
  regular (non-fatal) `Err` to the caller. Falls back to an unguarded
  `security` call, logged once, on a machine with no `timeout` binary on
  `PATH`.
- **robustness-02 through robustness-05.** Further hardening fixes from the
  same audit pass (see individual commits for detail).
- **efficiency-01.** Closed a wasted-work finding from the audit pass.
- **concurrency-03 [narrowed].** Tightened the scope of a previously
  over-broad lock/critical section identified in round 3 of the audit.

## [0.5.0] - 2026-09-07

Cross-platform release. Linux and Windows get real `Platform` trait
implementations (menu bar, secure secret storage, autostart, paths) instead
of `cfg(target_os)` stubs, Codex gains full account switching, and the menu
gets a multi-provider-ready flat redesign.

### Added
- **Linux platform support.** Real `Platform` trait impl backed by
  `tray-icon`/`libayatana-appindicator3` (tray), the D-Bus Secret Service
  (`keyring`, with a permission-protected `~/.config/usagio/secrets.json`
  fallback when no Secret Service daemon is reachable), XDG autostart
  (`~/.config/autostart/*.desktop`), and XDG base-dir paths. See
  `packaging/linux/DEPENDENCIES.md` for build/runtime deps.
- **Windows platform support.** Real `Platform` trait impl backed by Win32
  tray APIs, Windows Credential Manager, a `HKCU\...\Run` autostart entry,
  and `%APPDATA%` paths. See `packaging/windows/DEPENDENCIES.md`.
- **Codex account switching.** Codex moves from usage-reporting-only to full
  `switch`/`start`/`continue` support via `auth.json` rewrite, matching
  Claude's account-switching model.
- **Menu-bar redesign.** Flat one-line-per-account main menu (scales to all
  15 provider slots instead of one big status block per provider), a
  Settings submenu tree, and native OS file dialogs (`rfd`) for Backups
  Save/Restore instead of a Terminal-only flow.
- **macOS `.app` bundle.** The universal tarball now ships `usagio.app`
  alongside the bare binary, giving Login Items a real icon instead of the
  generic "exec" glyph; ad-hoc signed (not yet notarised — no paid Apple
  Developer account).
- **Adaptive poll cadence.** `watch`'s background poll tightens its interval
  as an account approaches its swap trigger, rather than a fixed cadence
  throughout.
- **`rc-release.yml`.** Push a `vX.Y.Z-rcN` tag to build and publish the same
  three artifacts as a real release (as a GitHub prerelease) without
  touching the Homebrew tap, so the full build/package/attest/publish
  pipeline can be validated end-to-end before cutting the real tag.
- **CI matrix.** `ci.yml`'s `check` job now runs on macOS, Linux, and
  Windows (previously macOS-only), with a strict-cfg lint enforcing that all
  OS-specific code lives behind the `Platform` trait rather than scattered
  `cfg(target_os)`.

### Fixed
- A full pre-release code audit (H1-H4, M1-M14) closed: silent
  `notification_config` parse failures now logged instead of silently
  resetting; an aborted config restore no longer defaults old-count to 0;
  `toggle_autoswap`'s read-modify-write is now atomic under the state lock;
  a Codex TOCTOU on `auth.json` creation closed (0600, atomic); the config
  restore flow now goes through `save_state_safe` and stashes to
  `backups/`; rapid "Refresh usage now" clicks are deduped with an
  in-flight guard; `request_quit()` called before the event loop starts is
  now honored instead of dropped; `write_auth_json_atomically`'s error
  cases are differentiated; a same-thread runtime check guards `TrayState`;
  double-clicking the `.app` bundle now opens the menu bar instead of
  running the CLI's default `list` command; the menu no longer shows a
  stray `locked · ` prefix on a locked account's countdown row.
- **`release.yml` (H4):** `librsvg` is now installed before
  `generate-icns.sh` runs, so the very first tagged release doesn't fail
  mid-job (after the build already succeeded) for want of `rsvg-convert`.
- **`release.yml` (M13, M14):** only one of the three release jobs
  (`build-macos`) generates GitHub's auto release notes — the other two
  upload artifacts additively instead of racing to write the release body;
  the Homebrew tap-bump's perl/sed regex surgery is validated with `ruby -c`
  plus a structural check on the `install` block before pushing.

### Internal
- Real integration coverage closes the "compiles but was never actually
  exercised" gap on OS-integration surfaces: a live GTK/appindicator tray
  init under `xvfb-run`, a real Secret Service D-Bus round-trip via an
  unlocked `gnome-keyring-daemon`, and the real-registry-write Windows
  autostart test all now run on every push instead of being `#[ignore]`d or
  verified only by `cargo build` linking successfully.
- Backups Save/Restore file dialogs now route through a
  `Platform::file_dialog()` trait method with a capturing mock for the
  click-handler logic, since the Linux `xdg-desktop-portal` backend isn't
  practical to exercise headlessly in CI.

## [0.4.3] - 2026-09-07

Silences a recurring macOS Automation permission prompt and restores the
disabled/grey version row.

### Removed
- **"Launch at login" menu checkbox** (the one backed by
  `osascript → tell application "System Events" → make login item …`).
  Every `brew upgrade` changed the binary hash → macOS treated the new
  binary as a different app → re-prompted "usagio wants access to
  control System Events" on the next poll. Path was already redundant
  with `usagio install`, which registers a proper launchd
  `LaunchAgent` plist. **`usagio install` / `usagio uninstall`** are
  now the sole autostart entry points. To clean out the stale System
  Events entry a prior version installed, remove **usagio** from
  System Settings → General → Login Items → Open at Login.

### Changed
- **Version row is back to its own grey (disabled) row above Quit.**
  0.4.2 folded it into the Quit label to save a row; users noted the
  grey look and preferred right-alignment. NSMenu doesn't right-align
  a single label on a sibling item's row without dropping to
  `NSMenuItem.attributedTitle` + a right tab-stop paragraph style via
  objc, which is planned for 0.5.0's broader menu redesign.

## [0.4.2] - 2026-09-07

Menu declutter — removes a broken row and consolidates the footer.

### Removed
- **Context Ledger submenu.** Clicks shelled out to a new Terminal window via
  osascript, which silently failed for anyone who hadn't granted macOS
  Automation permission — a broken menu row is worse than no menu row. The
  CLI (`usagio context [--provider slug]`) is unchanged and remains the
  supported entry point. Related dead code + tests removed.

### Changed
- **Quit row now shows the version inline** (`Quit  ·  usagio v0.4.2`), so
  the version no longer eats its own disabled row above Quit. macOS NSMenu
  doesn't support arbitrary right-alignment for a submenu item, so it reads
  left-to-right rather than hard-right-aligned.

## [0.4.1] - 2026-09-07

Hotfix for a file-descriptor leak that could exhaust the macOS default
NOFILE cap (256) within hours of running the menu-bar app, causing every
subsequent state.json read, DNS lookup, and Keychain call to fail with
`Too many open files`. Symptom the user sees: `capture failed`, blank
usage cells, `usagio switch` refusing to run.

### Fixed
- **fsnotify watcher no longer watches `$HOME`.** `Provider::credential_paths`
  for Claude returns `~/.claude.json` whose parent directory is the user's
  home. Registering a watcher on that parent turned the NonRecursive-on-macOS
  emulation into a file-descriptor firehose — every log file under
  `~/.config/gcloud/logs/`, image caches, etc. got tracked. `spawn_watchers`
  now skips parents equal to `$HOME` or `/`; the periodic `absorb_all_lagging`
  poll picks up `~/.claude.json` writes within one watch cycle (~30s worst
  case vs. ~2s under fsnotify).
- **RLIMIT_NOFILE raised at startup** from macOS's stock 256 to 4096 (or the
  hard cap, whichever is smaller) as belt-and-suspenders — a menu-bar that
  keeps fsnotify watchers open, opens state.json on every poll, does DNS,
  and talks to the Keychain has no business running under 256.
- **`usagio install`** no longer prints two near-identical warnings about
  a co-existing `~/.config/claude-usage/` and `~/.config/usagio/`.
- **`usagio install`** no longer prints `Unload failed: 5: Input/output error`
  when the legacy launchd plist is already unloaded (typical after reboot).

### Tap
- `Formula/usagio.rb`: dropped the `oldnames "claude-usage"` DSL call
  (removed in Homebrew 6.x); rename is now handled by `tap_migrations.json`
  at the tap root.

## [0.4.0] - 2026-09-06

Big-bang release. Rebrand from **claude-usage** to **usagio**. Refactored into
a core+agents architecture; adds OpenAI Codex support alongside Claude with 13
more provider slots stubbed and ready to fill.

### Renamed
- Project renamed from `claude-usage` to `usagio` — now tracks usage across
  Claude Code, Codex, and (via feature-gated stubs) every other AI-coding CLI.
- Binary, crate, config directory (`~/.config/claude-usage/` →
  `~/.config/usagio/`), launchd label
  (`com.claude-usage.menubar` → `com.mattjackson.usagio.menubar`), macOS Login
  Items entry, log filename, and bundle identifier all migrate on first run
  (atomic rename with cross-device copy+delete fallback; idempotent).
- macOS Keychain service string stays `"claude-usage"` for backwards
  compatibility — existing tokens are preserved without a re-login.

### Added
- **Multi-provider architecture.** New `Provider` trait + registry with 15
  slots (Claude + Codex live; 13 stubs: opencode, Gemini CLI, Qwen, Copilot
  CLI, Cursor Agent, Amazon Q, Cline, Grok, Kimi, and API-key providers
  OpenRouter, DeepSeek, Z.ai, Fireworks, Synthetic, Vertex AI). All gated
  behind default-on Cargo features.
- **Menu redesign.** Flat one-line-per-account row (`agent · email · S % ·
  W % · ✓`), right-arrow submenu for details, per-provider icons on section
  headers, countdown-when-locked (`locked · 23h 52m`).
- **Never-re-login credential sync.** fsnotify watchers on every provider's
  credential paths + absorb + provider-trait extension so vendor-CLI token
  rotations never strand our stored copy; last-chance fallback re-reads
  on-disk credentials before flagging any account as `needs_relogin`.
- **Analytics.** Usage log (`~/.config/usagio/history.YYYY-MM.ndjson`),
  weighted-linear-fit burn-rate forecast (`empty in ~40 m · 6 m before
  reset`), model→USD cost tracking, subscription verdict (`Cancel /
  Downgrade / Keep / Upgrade`).
- **Context Ledger.** Audit what each CLI auto-injects into its context per
  turn (`~/.claude/CLAUDE.md`, skills, MCP tool schemas, subagents, plugins);
  available as `usagio context` and via the menu.
- **Overwrite protection.** `save_state` refuses silent account drops
  (dumps rejected states to `/tmp/usagio-state-rejected-<ts>.json` for
  evidence), rolling backups in `~/.config/usagio/backups/`, `Settings ▸
  Backup Config` menu, and a test-isolation tripwire that panics if any
  unit test tries to touch the real `~/.config/usagio/`.
- **Platform trait.** `MenuBackend` / `SecretStore` / `Autostart` / `Paths`
  facade behind `Platform`; macOS wired (keychain via `security`, launchctl,
  `~/.config`), Linux + Windows stubs behind `cfg(target_os)` (real impls
  target v1.0).
- **Notifications.** Threshold (70 / 90 %), reset-back, and weekly-pace
  triggers via `notify-rust`; once-per-crossing dedup persisted in state.
- CLI additions: `usagio context [--provider SLUG] [--project PATH]`,
  `usagio report --pace|--pricing|--verdict`.
- Website at usagio.dev (Astro 5, dark mode, alternating usage-state
  layout, GitHub icon, 404 page); `THIRD_PARTY_NOTICES.md` with icon +
  dependency attribution.

### Changed
- `state.json` v1 → v2 (providers.<slug>.accounts, `secret_ref` pointers,
  `Vec<UsageWindow>` for deterministic ordering); v1 auto-migrates on first
  launch.
- `REFRESH_SKEW_SECS` 300 → 900 (refresh 15 min before expiry instead of 5).
- Menu: provider section only renders if that provider has ≥ 1 captured
  account; "Capture current login" submenu filters to providers with
  `supports_usage=true`; API-key providers grouped under `Paste API key ▸`.
- Accounts sort by soonest-expiration on add rather than add-order.
- `CLAUDE_CODE_OAUTH_TOKEN` env override surfaces a disabled row and
  skips the provider from auto-swap.
- `LAUNCHD_LABEL` → `AUTOSTART_LABEL` (OS-agnostic naming).
- Rust MSRV bumped to 1.88.

### Fixed
- **CRITICAL:** `switch_to_guarded` self-deadlock — `absorb_before_switch`
  re-acquired the state lock via `Provider::absorb_credential` and blocked
  forever (per-open-fd `flock` semantics). Made `with_state_lock`
  thread-local reentrant.
- **HIGH:** OAuth 400 `invalid_grant` was lumped into generic HTTP errors
  and swallowed; account carried a dead grant forever. Now typed as
  `RefreshError::InvalidGrant`; flags `Account.needs_relogin`; `cmd_token`
  and `refresh_usage_cache` both run `last_chance_fallback` before flagging.
- `spawn_watchers` skipped credential paths whose parent didn't exist at
  startup (fresh installs missed every fsnotify event). Now creates the
  parent (`0700`) before registering.
- `refresh_inactive_if_stale` snapshotted `active` outside the state lock
  (a mid-tick switch could refresh the just-became-active account). Now
  snapshots and re-checks under the lock.
- `store::config_dir` silently returned an empty/relative `PathBuf` when
  the platform Paths impl couldn't resolve `$HOME`. Now errors with
  actionable context.
- `choose_swap_target` filters out `needs_relogin` accounts so auto-swap
  can't hand a working login over to a dead account.

### Security
- **`save_state_safe`** refuses account drops without an explicit
  `Account::remove()` flag; rejected states dumped to
  `/tmp/usagio-state-rejected-<ts>.json` for post-mortem.
- **Rolling backups** — 20 timestamped copies of `state.json` in
  `~/.config/usagio/backups/`, one-command restore via `Settings ▸ Backup
  Config ▸ Restore from backup`.
- **Test isolation guard** — `store::config_dir()` panics if called from a
  `#[cfg(test)]` context without a `ScopedConfigDir` / `TestConfigDir`
  fixture active. Prevents the exact "test wipes prod state" incident that
  surfaced during this cycle.
- **Anthropic ToS disclaimer** in menu About + website footer + README:
  usagio uses OAuth tokens issued to your own accounts; provider ToS may
  restrict this use.

### Notes
- **Codex** support is functional but marked USAGE ONLY in v0.4.0;
  switching enabled in v0.5.0 after Codex proof-of-trait validation.
- **Linux / Windows** Platform trait implementations are skeleton stubs
  behind `cfg(target_os)` so cross-compile links; real impls target v1.0.
- **Keychain service string** stays `"claude-usage"` — renaming would
  strand every existing token. Documented at the constant site.

## [0.3.1] - 2026-09-05

### Changed
- **CI/release actions bumped off Node.js 20.** `actions/checkout` (→ v7.0.1),
  `actions/attest-build-provenance` (→ v4.2.2), and `softprops/action-gh-release`
  (→ v3.0.3) now run on Node.js 24, clearing GitHub's Node 20 deprecation warnings.
  All remain pinned to commit SHAs. No binary changes.

## [0.3.0] - 2026-09-05

### Added
- **Proactive flip-back.** Auto-swap now returns to an account after its 5h session
  resets — as long as it's still the best one to be on (soonest weekly reset) — so
  the daemon keeps draining each account's weekly quota in order instead of stranding
  it after a single session. Guarded by the existing swap cooldown / no-return
  window, plus a headroom margin so two accounts sharing a weekly reset don't
  ping-pong. Proactive swaps are labelled "Flipped back to …" and logged with
  `"reason": "proactive"`.
- **Priority-ordered menu.** The menu-bar dropdown lists accounts by swap priority
  (the account to use next on top, maxed-out ones last) instead of insertion order.
  The CLI keeps insertion order.

### Changed
- **Swap-target eligibility is now session-gated.** A swap/return target must have a
  **session** at or below the ceiling and a **weekly** below the trigger, rather than
  requiring the max of both under the ceiling. This lets the daemon return to an
  account whose weekly is high (but not yet maxed) once its session frees up, to
  finish spending that weekly before it resets.

## [0.2.0] - 2026-09-05

Post-audit hardening milestone. A full multi-lens code audit (10 review lenses
plus opus escalation and adversarial verification rounds) drove the following
fixes; every top finding was independently confirmed before fixing.

### Fixed
- **Concurrent token clobbering.** A `switch` and the background poll each
  snapshot an account's tokens *before* taking the state lock, then wrote them
  back unconditionally — so a refresh-token rotation landing in that window was
  overwritten with a stale, already-superseded single-use token, breaking the
  next refresh. Token writes are now recency-guarded (`set_tokens_if_newer`), and
  `switch` uses whichever tokens are freshest at commit time.
- **Auto-swap overriding a manual switch.** The daemon chose a swap target from a
  snapshot then switched with no compare-and-set; a manual switch in the gap was
  silently reverted. The swap now only commits if the expected account is still
  active.
- **`expires_at` overflow.** `ensure_fresh` used non-saturating arithmetic; a
  corrupt `expires_at` (e.g. near `i64::MIN` from a malformed state.json) could
  panic the daemon (debug) or wrap and never refresh (release). Now saturating.
- **OAuth refresh without a rotated token.** The refresh response *required*
  `refresh_token`, but it's optional (RFC 6749 §6); a valid response omitting it
  aborted the refresh. The existing refresh token is now kept in that case.
- **Half-applied switch hardening.** The `~/.claude.json` rollback no longer
  swallows its own error (a double-fault is surfaced) and now preserves the
  file's permission mode; its temp file is cleaned up on failure.
- **Hot-swap relaunch never exits into a dead state.** If `launchctl kickstart`
  (launchd) or the bare-run self-spawn fails, the app now stays alive on the
  current binary and logs it, instead of exiting with no replacement.
- **Re-capture no longer wipes cached usage.** `capture` on an existing account
  now preserves its usage snapshot (it only refreshes identity/tokens).
- **`report` no longer mixes accounts.** Weekday/hour consumption deltas are only
  computed between consecutive samples of the *same* account.
- **Log hygiene.** The usage-fetch error no longer folds the raw HTTP response
  body into the error/debug log (matching the token endpoint's existing rule).
- **`toggle_login_item`** now surfaces an osascript failure instead of silently
  no-opping, and the Login Item AppleScript escapes the interpolated path.

### Changed
- **Menu-bar CPU/IO.** The 0.75s UI tick no longer re-reads+parses `state.json`
  every tick (now gated on file mtime) nor forks an `osascript` to probe the
  Login Item every tick (now probed at most once a minute, refreshed instantly
  when toggled).
- Menu redraw signature now includes the Opus reset countdown, so a changing Opus
  reset no longer leaves a stale value on screen.
- `left_at` no-return state is pruned so it can't grow unbounded over a long-lived
  daemon.

### Internal
- Shared log-rotation helper (`logging::rotate_if_large`) used by both the debug
  log and history.jsonl. Extracted pure helpers (`identity_matches`,
  `launchd_managed_from_env`, `write_bytes_atomic_mode`) and added 10 unit tests
  covering the keychain-adoption gate, swap hysteresis, backoff, atomic-write
  mode application, and UTF-16 styling offsets (incl. astral characters).

## [0.1.10] - 2026-09-05

### Fixed
- **Hot-swap on `brew upgrade` now actually restarts the menu bar.** The running
  app is a launchd agent, and the old relaunch spawned a child then exited — but
  the child was in the job's process group, which launchd SIGKILLs when the main
  process exits (`AbandonProcessGroup` defaults false), so the replacement died
  with us and (with `KeepAlive=false`) was never restarted. The launchd instance
  now asks launchd to restart the job (`launchctl kickstart -k gui/<uid>/<label>`)
  instead of self-spawning; bare/from-source runs keep the orphan-survives
  self-spawn. (Upgrading *from* 0.1.9 still needs one manual restart since the old
  binary does the relaunch; 0.1.10 onward hot-swaps correctly.)

## [0.1.9] - 2026-09-05

### Changed
- **Menu polish, battery-menu style.** Account rows now render their trailing
  `S% / W%` **right-aligned** at a fixed tab stop, the **active account is bold**
  (the checkmark on the row is gone), and any percentage in a danger band is
  **colored** — amber at ≥80%, red at ≥95% — so a nearly-spent account is obvious
  at a glance. The same coloring applies to the top info line and the per-account
  session/weekly/opus stat rows.

### Internal
- These effects need `NSMenuItem.attributedTitle`, which muda's plain-string API
  can't set. Rather than depend on an unreleased muda fork, we build the muda menu
  as before (so clicks/structure/events are unchanged) then walk the native
  `NSMenu` via muda's public `ns_menu()` and set attributed titles ourselves with
  objc2 (right `NSTextTab` paragraph style, bold `NSFont`, `systemOrange`/`systemRed`
  over the percentage ranges). Upstream muda PR
  [#399](https://github.com/tauri-apps/muda/pull/399) adds a typed
  `set_attributed_title`; if it merges and ships we migrate the ~80-line objc2
  helper to a couple of calls.

## [0.1.8] - 2026-09-05

### Added
- **Hot-swap on `brew upgrade`.** A running menu-bar app detects when the binary
  is replaced and relaunches itself into the new version — no manual restart. The
  launchd login item now targets the stable `<brew-prefix>/bin/claude-usage`
  symlink instead of the versioned Cellar path an upgrade deletes.

### Removed
- The menu's "Refresh now" item. It was the only user-triggered off-schedule
  usage fetch and could contribute to rate limiting; usage now refreshes solely on
  the scheduler tick.

## [0.1.7] - 2026-09-05

### Fixed
- **The menu-bar menu no longer closes on its own.** Dropped the `tao` dependency
  and drive the app on a native `NSApplication` run loop with an `NSTimer`
  scheduled in the default run-loop mode, so the open status menu (which runs in
  `NSEventTrackingRunLoopMode`) is never dismissed by the event loop. Root cause:
  tao registered its run-loop observer/timer/source in `kCFRunLoopCommonModes`
  (upstream: tauri-apps/tao#1324, PR #1325).
- "updated Xm ago" now actually ticks — the menu re-renders from cached state
  every second instead of only on a poll.

### Added
- Auto-swap submenu: **"Switch to best account now"** — immediately move to the
  account that has room and whose weekly limit resets soonest (stays put if you're
  already on the best one).

### Changed
- Account headers in the menu read `email   xx% / xx%` (dropped the S/W prefixes).

## [0.1.6] - 2026-09-05

### Fixed
- Keychain access reverted to the `security` CLI. v0.1.5's Security.framework
  (`security-framework`) call made macOS prompt for Keychain access on every launch
  from the unsigned brew binary; the CLI path doesn't prompt. (The write blob is
  visible in `security`'s argv — LOW risk under the single-user threat model. This
  will move back to Security.framework once the app ships code-signed.)

### Removed
- Dead `ask_name` menu helper (capture/remove no longer prompt for a name) and the
  now-unused `security-framework` dependency.

## [0.1.5] - 2026-09-05

### Changed
- **Accounts are now identified by email, not a made-up name.** `capture` takes no
  name and keys on the account's email; `switch`/`start`/`continue`/`token`/`rm`
  accept a full email or a unique prefix (ambiguous prefixes error and list the
  matches). Old name-keyed `state.json` files migrate automatically on load
  (email backfilled from the stored identity; the active name mapped to its email).
- Removed the `rename` command/menu item (emails are fixed by the account).
- Menu bar: each account is now a **submenu** (switch · session/weekly/opus stats
  with reset countdowns · "updated Xm ago" · Remove); auto-swap is a single
  **"Auto-swap at high usage" submenu** (Off / 90 / 95 / 98); "Quit claude-usage"
  is now just "Quit".
- Keychain access goes through Security.framework (`security-framework`) instead of
  the `security` CLI, so tokens are never passed on a process command line (argv).

### Fixed
- **Switching is now atomic.** The identity is resolved first (a switch to an
  identity-less account while offline now errors instead of half-applying);
  `~/.claude.json` is written before the keychain, and the keychain write is the
  commit point — on failure `~/.claude.json` is rolled back. No more "switch
  reported success but the account didn't change."
- **`sync_active_from_keychain` verifies identity** (accountUuid, fallback email)
  before adopting keychain tokens, so a `/login` into a different account no longer
  silently overwrites the tracked account's tokens.
- **Cross-process state lock.** All state read-modify-writes take an advisory file
  lock, and the scheduler does its network I/O outside the lock then reloads and
  merges under it — a concurrent daemon poll and CLI/menu switch can no longer
  clobber each other.
- Auto-pick / auto-swap tie-break now prefers **more** headroom (lower usage) among
  equally-soon-resetting accounts (was inverted).
- `~/.claude.json`: the previous account's `userID` is removed when the new account
  has none (no stale identity pairing).
- `history.jsonl` is now size-capped/rotated like the debug log; the launchd agent
  no longer captures an uncapped stdout/stderr log.
- Menu-bar: the snapshot is computed before taking the UI lock (no stalls across
  blocking `osascript`/disk reads); a poisoned lock is recovered consistently.
- Saturating arithmetic on token-expiry and cache-age math; temp files cleaned up
  on rename failure and created owner-only; OAuth error bodies are no longer logged.

## [0.1.4] - 2026-09-05

### Added
- `rename` command (CLI `claude-usage rename <old> <new>`, and Rename/Remove in
  the menu bar) for managing captured accounts.
- `--version` / `-V`.
- Per-account **cached usage** in state, refreshed only by the scheduler.
- A debug log at `~/.config/claude-usage/claude-usage.log` (no secrets).
- Unit tests (store/usage/main/oauth) and black-box CLI integration tests.

### Changed
- **Usage is fetched only on the scheduler tick, never on switch or ad-hoc
  commands.** `list` and the menu bar read the cache (shown as "updated Xm ago"),
  so ordinary use can no longer trigger HTTP 429s.
- Menu bar runs **Dock-less** (accessory activation policy) — truly background.
- The open menu is no longer dismissed by background refreshes — it rebuilds only
  when the displayed data actually changes.
- Profile-backfilled account identity is now **persisted**, so accounts captured
  before the identity fix self-heal on first switch and later switches make no
  network calls.
- CI hardening: build-provenance attestation, SHA-pinned actions, concurrency,
  `--locked` release builds.

### Fixed
- Transient usage-fetch errors (e.g. 429) keep the last-known percentage instead
  of showing `!`, with exponential poll backoff.
- `~/.claude.json` rewrites preserve the original file mode and no longer re-sort
  keys (`preserve_order`).
- Case-insensitive account matching also applies when clearing the active account
  on `rm`.

## [0.1.2] - 2026-09-05

### Fixed
- **Switching now actually changes the active account.** A switch also writes the
  `oauthAccount` identity in `~/.claude.json` (not just the Keychain token), which
  is what Claude Code uses to select the account. `capture` snapshots this
  identity; existing accounts are backfilled from the profile API on switch.
- Account names are matched case-insensitively (`personal` == `Personal`).

### Changed
- Removed in-app auto-update; upgrades are handled by `brew upgrade`.
- Menu bar: percent-only title showing the **session** (5h) utilization, a version
  line, "Launch at login" clarified, and instant refresh when the active account
  changes from the CLI.
- Switch messaging clarified: new `claude` sessions use the account; already-running
  sessions keep theirs until restarted.

## [0.1.1] - 2026-09-05

### Changed
- Release automation: each `v*.*.*` tag now auto-bumps the Homebrew tap formula,
  so `brew upgrade` picks up new versions.
- Releases fail fast if the git tag doesn't match the `Cargo.toml` version.

## [0.1.0] - 2026-09-05

### Added
- Multi-account usage dashboard (`list`) showing the 5-hour session and 7-day
  weekly utilization for every captured account, with reset countdowns.
- `capture` — snapshot the Claude account you are currently logged into from the
  macOS Keychain and store it under a friendly name.
- Instant account switching (`switch` / `start` / `continue`) by writing the
  chosen account's login into the shared Keychain item, which every running
  `claude` process adopts on its next request — no browser `/login`.
- Auto-pick: with no name, `switch`/`start`/`continue` choose an account that has
  headroom and whose weekly limit resets soonest.
- `watch` — auto-swap daemon that moves off an account at 95% utilization to one
  with room, using a hysteresis band (trigger 95% / target ≤85%), swap cooldown,
  and no-bounce-back to avoid thrashing. Native notifications on swap and when no
  account has room.
- macOS **menu-bar app** (`menubar`) — live usage % in the menu bar, click-to-switch
  accounts, auto-swap toggle (90/95/98), capture-login, start-at-login, and quit.
- `install` / `uninstall` — run the menu-bar app (which includes the auto-swap
  daemon) at every login via a launchd agent.
- **Self-update** (`update`, plus a once-daily background check) — downloads the
  latest release, verifies its SHA-256 checksum, replaces the binary, and relaunches.
- `report` — usage patterns by weekday, hour of day, and per-account weekly peak.
- `token` — print a fresh access token for scripting.
- Local, owner-only token store at `~/.config/claude-usage/state.json` (0600).

[Unreleased]: https://github.com/MattJackson/usagio/compare/v0.9.0...HEAD
[0.9.0]: https://github.com/MattJackson/usagio/compare/v0.8.9...v0.9.0
[0.8.9]: https://github.com/MattJackson/usagio/compare/v0.8.8...v0.8.9
[0.8.8]: https://github.com/MattJackson/usagio/compare/v0.8.7...v0.8.8
[0.8.7]: https://github.com/MattJackson/usagio/compare/v0.8.6...v0.8.7
[0.8.6]: https://github.com/MattJackson/usagio/compare/v0.8.5...v0.8.6
[0.8.5]: https://github.com/MattJackson/usagio/compare/v0.8.4...v0.8.5
[0.8.4]: https://github.com/MattJackson/usagio/compare/v0.8.3...v0.8.4
[0.8.3]: https://github.com/MattJackson/usagio/compare/v0.8.2...v0.8.3
[0.8.2]: https://github.com/MattJackson/usagio/compare/v0.8.1...v0.8.2
[0.5.0]: https://github.com/MattJackson/usagio/compare/v0.4.3...v0.5.0
[0.4.0]: https://github.com/MattJackson/claude-usage/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/MattJackson/claude-usage/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/MattJackson/claude-usage/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/MattJackson/claude-usage/compare/v0.1.10...v0.2.0
[0.1.10]: https://github.com/MattJackson/claude-usage/compare/v0.1.9...v0.1.10
[0.1.9]: https://github.com/MattJackson/claude-usage/compare/v0.1.8...v0.1.9
[0.1.8]: https://github.com/MattJackson/claude-usage/compare/v0.1.7...v0.1.8
[0.1.7]: https://github.com/MattJackson/claude-usage/compare/v0.1.6...v0.1.7
[0.1.6]: https://github.com/MattJackson/claude-usage/compare/v0.1.5...v0.1.6
[0.1.5]: https://github.com/MattJackson/claude-usage/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/MattJackson/claude-usage/compare/v0.1.2...v0.1.4
[0.1.2]: https://github.com/MattJackson/claude-usage/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/MattJackson/claude-usage/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/MattJackson/claude-usage/releases/tag/v0.1.0
