# ADR 0013: Health is persisted progress

## Status

Accepted.

## Context

The daemon can look alive while the pipeline is stuck: threads are running, triggers are arriving, and nothing new is stored. The opposite is also true. A static screen correctly skips frames whose picture and accessibility text have not changed, and a locked or excluded window is skipped on purpose. Neither case is a stall.

Disk free space chatters around a threshold. A process that flips between degraded and running every few seconds would flap JPEG quality and idle captures. A full disk, a database fault, and a crash loop are different: capture has to stop, and it has to stay stopped until someone resumes it. The database file is the user's history. Deleting it is not recovery.

## Decision

`HealthReport.healthy` is true only when the state is running, the database writer is ok, and ungated work has not been waiting for 120 seconds. The report has no "thread alive" field.

A stall is triggers arriving, work that is not a privacy or system gate skip and not an unchanged frame, and no new persisted frame for 120 seconds. The supervisor marks `Degraded(Stalled)` and restarts the pipeline once. Further restarts wait 30 seconds, then double, capped at 5 minutes. A persisted frame clears the stall and the backoff. An unchanged frame counts as the picture already being stored, so a static screen does not restart.

Free space below 5 GB degrades capture: JPEG quality 30, idle captures off. It recovers only at 6 GB or more, so hovering just above 5 GB does not flap. Below 2 GB the state is `Faulted(DiskFull)`, the gate stops before pixels, and the user is told. That fault does not clear itself when space returns.

A writer fault is `Faulted(DbFault)`. The health report's recovery text is `aftersight doctor`. The daemon does not delete the database and does not run an integrity repair.

The process sets a panic hook that redacts the payload and exits. An unclean exit leaves a marker in the runtime directory. The next start counts it. Three counts in ten minutes start `Stopped(CrashLoop)` and do not open capture. A graceful shutdown removes the marker. SIGTERM stops triggers, drains the pipeline for at most 5 seconds, checkpoints the WAL, and ends the session row.

## Consequences

The menu indicator stays Recording while stalled, because a frame can still be persisted. `/health` is the surface that says the capture is not healthy. `aftersight doctor` is a later command; this daemon only names it.
