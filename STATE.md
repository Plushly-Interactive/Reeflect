# STATE
Now: 1.7.1; Linux AppImage (Deck, KDE) runs and tracks; Game Mode untested.
## Recent
- 11-29: Arch build steps in `docs/features/linux-app.md`; script sets `NO_STRIP`. Untried on Arch.
- 11-28: Linux app on the Deck: KWin focus, PipeWire audio, login unit. 24 Linux, 27 Windows tests pass.
- 11-28: `host.js` lost its top-level await (WebKitGTK ran pages early); version comes from `js_init_script`.
- 11-23: A crash blanked `prefs.json`; settings lost. Saves now rename a temp file; a damaged file falls back to `prefs.json.bak` or empty. 27 tests pass.
- 11-17: Controller input keeps the foreground game active; 24 app tests and a live Pro Controller read pass.
## Handoff
- Next: build and install a new MSI (has the settings fix); play a Steam game with only a controller for 6 minutes; check active time.
- Android: rebuild (`npm run android:debug`); Poco X6 Pro and 7-minute sleep checks await the owner.
- Git: committed locally; no push.
## Open questions
- `ownRow` drops `source`/`label` on a cut phone row.
- `resolveFavicons` matches Chrome's globe by bytes; a Chrome update can break the swap.
- `path` view throws `null.split` without `ids`.
