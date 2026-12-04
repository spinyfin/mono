# Gatekeeper threshold measurement

Before enabling `background_coordinator`, measure the five provisional caps against an exported database snapshot. The fixture tests verify query semantics; their authored values are not production calibration.

Run each SQL file in this directory against a supplied snapshot with SQLite read-only mode, for example:

```sh
sqlite3 -readonly /absolute/path/to/snapshot.db < /absolute/path/to/work-db/calibration/peak_live_signals_per_execution.sql
```

Repeat for the other four SQL files. Record the snapshot date, population size and returned peaks in the rollout evidence. Compare live signals and consecutive question rounds with the provisional limits of 2, rolling-hour signals with 4, queued seconds with 180, and evaluation seconds with 300. Empty populations return zero and do not justify enabling the feature. Review the observed peaks and headroom, update the protocol defaults if necessary, and run the routing tests before enabling. These queries read historical tables only and do not enable the feature or change the snapshot.
