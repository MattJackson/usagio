# usagio 1.2.0

- Added: Antigravity (Google's `agy` CLI, Gemini on Google AI Pro/Ultra). Capture its login, watch each account's Gemini quota, and switch accounts like Claude and Codex.
- Changed: every provider runs through one code path; notifications, history and reports now cover all providers, not only Claude.
- Changed: `state.json` moves to schema 3 on first run (Claude's accounts move under `providers.claude`). Older versions can't read it afterwards.
- Changed: Claude's Opus weekly limit shows with the per-model limits ("Opus 7d").
