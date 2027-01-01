# Questions in plain words

```
SERVER_ASK_MODEL=claude-haiku-5-5 ANTHROPIC_API_KEY=<your key> beengad mydata 4406 --insecure
```

```sql
ASK 'which 5 customers spent the most this year?';   -- the SQL and what came of it, then the rows
ASK 'cancel order 12';                                -- the SQL, held
ASK CONFIRM 13;                                       -- run it: 13 is the question's number
SHOW QUESTIONS;                                       -- yours, or everyone's for an account with every right
SHOW ASK PROMPT;                                      -- what the model is told before your question
```

| Setting | |
|---|---|
| `SERVER_ASK_MODEL` | the Claude model. Without it `ASK` is off and nothing is ever sent |
| `ANTHROPIC_API_KEY` | your key. You pay Anthropic for what is used; each answer shows its tokens |
| `SERVER_ASK_CAPS=100,1000000` | questions a day for each account, and the most rows a question's SQL may read |
| `SERVER_ASK_EFFORT=low` | `low`, `medium` or `high` |

## What is sent, and what isn't

**Sent to Anthropic:** your question, and the names, types, owners, indexes and comments of the tables your account may read. **Not sent:** any row or value, or the name of a table you can't read. What you type in the question itself is sent as you typed it.

Comments help. `amount DECIMAL(12,2) COMMENT 'in rupees, tax included'` tells the model what the name doesn't.

## What it may do

- A `SELECT` runs at once, with your account's rights.
- `INSERT`, `UPDATE` and `DELETE` wait for `ASK CONFIRM` from the same account. Rights are checked again then. A held change is gone after a restart: ask again.
- Anything else is refused: `DROP`, `ALTER`, two statements in one.

**A model can write SQL that runs and is wrong.** Read the SQL before you trust the number. It can't see your values, so a spelling it guesses may find nothing.

To try it without a key or a cost, `SERVER_ASK_MODEL=script:<file>` answers from a file of replies, one a line: `{"sql": "SELECT 1", "note": null}`.
