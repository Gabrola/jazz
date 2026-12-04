---
"jazz-tools": patch
---

Eliminate redundant SQLite catalogue reads and cold-connection schema parses on
server startup, deployment publication, and reopen, avoid opening a throwaway
reader connection in `open_runtime`, deduplicate schema compilations inside
`Catalogue::load`, and close the running runtime in place on shutdown instead
of reopening SQLite just before closing the store.
