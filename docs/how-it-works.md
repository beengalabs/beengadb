# How it works

Written for someone about to read the code. Each file in `engine/src` starts with its own explanation; this page says how they fit.

**The log is the truth** (`log.rs`, `sealed.rs`, `parts.rs`). A commit is one frame at its end, carrying a SHA-256 over itself and the hash before it. A damaged, missing or swapped frame breaks the chain and the server won't start on it. A frame cut short at the very end is what a crash leaves, and is cut off. Encrypted, each record is AES-256-GCM.

**Rows are in memory over pages on disk** (`store.rs`, `pages.rs`). A checkpoint saves only the blocks that changed, while writes go on. A start reads the pages' top and the log after the last checkpoint.

**Keys put rows by their owner** (`db.rs`, `catalog.rs`). A line's key starts with its order's, which starts with its customer's. All of a customer's rows are one stretch of the map, so reading or deleting them is one walk.

**Totals are changed with the row.** Each INSERT, UPDATE and DELETE changes the kept sums and counts of its owners. An open transaction's part in them is set apart, so others read the committed total and don't wait.

**A change to many rows can be kept as one rule** (`bulk.rs`). `UPDATE lines SET price = price + 1 WHERE orders_id = 7` may be written down as the rule itself, and worked into the rows as they're read or saved.

**Statements are planned once** (`query.rs`, `sql.rs`). Those that differ only in their values share a plan. A guard keeps a plan only where every value gives the same one.

**Who may run at once** (`turns.rs`, `small.rs`, `latch.rs`). Reads run beside reads. Small writes, those of a few rows by id, run beside other small writes with a short lock on each map they touch. Everything else has the database alone, for as short as we could make it. Commits that arrive together share one write and one sync.

**Few threads serve many connections** (`server/crew.rs`). Each crew looks after a group of connections. Those that mostly write are kept on a few of them.
