# fileop

File operations with undo for the whole system: copy, move, rename, trash, restore, one shared history.
Browse, agents and scripts all act through it, so any action can be seen and undone, whoever did it.
Design and rules: `~/system/docs/fileop.md`.

    fileop [--by WHO] [--json] copy|move SRC… DEST   (never overwrites; --progress with --json)
    fileop rename PATH NEW
    fileop trash PATH…                               (the system trash; a drive's own trash on other drives)
    fileop restore ID… | trash-list | empty [ID…] --yes
    fileop undo [ID] [--of WHO] | redo [ID] [--of WHO] | history [--of WHO] [-n N]

History: `~/.local/state/fileop/journal.jsonl` (or `$FILEOP_JOURNAL`), append-only JSON lines.

    cargo test                                        # real files and the real trash, in ~/.cache/fileop-test
    FILEOP_TEST_OTHER_DRIVE=/mnt/ssd/tmp cargo test   # also across drives
