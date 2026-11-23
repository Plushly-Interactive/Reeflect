# STATE
Now: 1.7.1; Windows counts controller input as activity.
## Recent
- 11-23: A crash blanked `prefs.json`; settings lost. Saves now rename a temp file; a damaged file falls back to `prefs.json.bak` or empty. 27 tests pass.
- 11-17: Controller input keeps the foreground game active; 24 app tests and a live Pro Controller read pass.
- 11-17: Quartet import: 30 new rows (36h27m) synced; 37 prior rows unchanged.
- 11-17: Single-site device bars pass at 390px and 1280px; 144 browser checks pass.
- 11-15: Blocked page shows stats 77–157 ms after opening; 31 smoke checks pass. App unverified.
## Handoff
- Next: build and install a new MSI (has the settings fix); play a Steam game with only a controller for 6 minutes; check active time.
- Android: rebuild (`npm run android:debug`); Poco X6 Pro and 7-minute sleep checks await the owner.
- Git: committed locally; no push.
## Open questions
- `ownRow` drops `source`/`label` on a cut phone row.
- `resolveFavicons` matches Chrome's globe by bytes; a Chrome update can break the swap.
- `path` view throws `null.split` without `ids`.
