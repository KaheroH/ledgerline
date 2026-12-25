# ledgerline

A personal finance TUI. Transactions come from your banks through [SimpleFIN Bridge](https://beta-bridge.simplefin.org), land in one SQLite file, get categorised by ordered rules, and show up as spending, cash flow, budgets and net worth.

## Setup

1. Link your banks at SimpleFIN Bridge and create a SimpleFIN Token for ledgerline.
2. Claim it once. The access URL it returns is stored at `~/.config/ledgerline/access-url` with mode 0600:

   ```sh
   ledgerline claim <token>     # or with no argument, paste it at the prompt
   ```

   A 403 here means the token was already claimed. If that wasn't you, revoke it at the bridge.
3. `ledgerline sync`, then `ledgerline`.

`ledgerline paths` prints where the database, access URL and logs live. `LEDGERLINE_DB` and `LEDGERLINE_ACCESS_URL_FILE` override the first two.

## Sync

The first sync reads the last 89 days, because the bridge caps a request at 90 and warns at exactly 90. Later syncs start 14 days before the last successful one to catch late postings. Requests are split into windows of at most 45 days, past which the bridge warns that it may start capping.

Transactions are keyed by account and the bank's transaction ID, so re-reading a window inserts nothing new. When the bank changes a known transaction's date, amount, description, payee or memo, those fields are refreshed. Categories and transfer flags are never touched by a sync. Pending transactions are skipped, because their IDs can change when they post.

Every run is recorded in the `sync_runs` table with its kind, request count and trace ID, whether it succeeded or not.

### With tend

`ledgerline sync --outcome` prints a tend outcome after the sync, for the tend dispatcher. It raises a follow-up for uncategorised transactions (`ledgerline:inbox`) and one per category over its budget this month, and completes the ones a later sync no longer reports. On htpc the timer's service only schedules the task (`~/.config/nixos/modules/tend/htpc.nix`), and the dispatcher runs the sync.

## Backfill

`ledgerline backfill` (or `S` in the TUI) fetches history older than the oldest stored transaction, walking backwards 45 days per request. How far back history goes depends on the bank. It stops at the first of these:

- 2 windows in a row with no transactions;
- the date given with `--since YYYY-MM-DD`;
- 20 requests in the last 24 hours, counting every sync and backfill. SimpleFIN Bridge asks for "24 requests or fewer per day" and disables access tokens that go well past it, so this leaves room for the daily timer;
- an error from the bridge that mentions a quota, limit or rate.

The summary line gives the reason it stopped and each account's oldest stored transaction. Running it again continues from there. A backfill never moves the start of the next sync.

## Classification

- A transaction is a transfer when it's flagged as one or sits in a category whose name starts with `Transfer` (`Transfer:Savings` and `Transfer:Credit card` come seeded). Transfers count as neither spending nor income.
- The flag is set automatically when an amount leaves one account and the same amount arrives in another within 4 days. `t` toggles it by hand, and auto-detection leaves anything you've set by hand alone. The flag wins over a non-transfer category, so a flagged transaction put in `Expenses:Dining` is still a transfer until `t` unmarks it.
- A `Transfer` category needs no flag, which covers one-sided transfers such as a payment to a credit card you don't sync. A rule into a `Transfer` category marks every match as a transfer.
- A transaction in a category whose name starts with `Income` is income. In any other category it's spending, net of refunds.
- Uncategorised money out is spending, and uncategorised money in is income.

Rules are case-insensitive regexes over the description, payee and memo joined by spaces. The first match wins, and rules re-run after every sync and every rule change. Rules own every transaction whose category came from a rule or that has none, so a category set by hand always stays. After `c` categorises a transaction, ledgerline offers a rule prefilled with the payee's leading words. Esc declines.

## Views

| Key | Tab | Panes |
|---|---|---|
| 1 | Inbox | uncategorised list, transfers marked ⇄ › selected transaction, with others sharing its description |
| 2 | Spending | month's categories, then its categorised transfers (⇄, net out of your synced accounts, not in the total) › their transactions › selected transaction |
| 3 | Cash flow | 12 months as a table \| the same months as bars |
| 4 | Budgets | categories vs monthly limit \| selected category over 12 months |
| 5 | Net worth | accounts › total history above the selected account's history, on a shared date axis |
| 6 | Rules | ordered rules with the transactions each wins › all transactions the selected rule matches |
| 7 | Flow | ledgerline's own telemetry (flowmap); `ledgerline --flow` opens straight on it |

Balance history is rebuilt backwards from each account's current balance through its transactions.

Keys: `↑↓`/`j k`/`e n` move, `←→`/`h l i`/Tab change pane, `[ ]` change month, `s` sync, `S` backfill, `c` categorise, `u` clear a category, `t` toggle transfer, `b` set a budget, `+ - d` reorder or delete rules, `?` help, `q` quit.

## Logs

JSON lines go to `$XDG_STATE_HOME/ledgerline/logs/ledgerline.<date>.jsonl`, with 14 days kept. The level comes from `LEDGERLINE_LOG` (EnvFilter syntax), and defaults to `info,ledgerline=debug`. Each user action runs in an `action` span with a `trace_id`. `ledgerline sync` reuses `LEDGERLINE_TRACE_ID` when one is set, so a trace can continue across processes. The access URL is never logged: only its host and path are.

## NixOS

```nix
inputs.ledgerline.url = "github:KaheroH/ledgerline";
# in a host module:
imports = [ inputs.ledgerline.nixosModules.default ];
services.ledgerline = {
  enable = true;
  user = "me";
  # schedule = "*-*-* 06:00:00";                         # OnCalendar
  # accessUrlFile = config.sops.secrets."ledgerline".path; # default: the file `claim` writes
};
```

The module runs `ledgerline sync` as that user on a timer, and adds the package to their PATH.

## Providers

Sync only talks to the `Provider` trait in `src/provider/mod.rs`. SimpleFIN is the only implementation so far. Teller or Plaid would each be a new module there.
