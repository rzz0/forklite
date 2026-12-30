# forklite-mcp

An [MCP](https://modelcontextprotocol.io) server that lets a model work on **a
copy, in memory, of a SQLite database**. The model can query the copy, change
it, see exactly which rows differ from the file, go back, and write the result
to a new file. No tool writes to the file that was opened.

> "Remove the duplicated customers of shop.db, and show me what would change."

1. The model opens `shop.db` and gets its tables and a number for the copy.
2. It deletes the duplicates, in the copy.
3. It asks what changed: 14 rows of `customers`, and 3 of `orders` that a
   trigger deleted with them.
4. It did not mean the 3, so it goes back to the start and does it another way.
5. You agree, and it exports to `shop-clean.db`.

It is an early version: it was tested with the client of the official SDK, and
is not published on PyPI yet.

## Adding it to an application

Build it from a checkout of the repository, with Python 3.11 or later:

```sh
python -m pip install ./forklite-mcp
```

The application starts the server and talks to it over its standard input and
output. No port is opened. Many applications read a JSON file like this one;
give the whole path of `forklite-mcp` if it is not on the `PATH` of the
application:

```json
{
  "mcpServers": {
    "forklite": {
      "command": "forklite-mcp",
      "args": ["/home/me/databases"]
    }
  }
}
```

The folder is required, and there can be more than one. The server opens
databases in these folders, and in the folders inside them, and makes new files
there. It reaches nothing else. A whole path has to begin as the folder was
given here, or as it is with its links followed.

## The tools

| Tool | What it does |
|---|---|
| `open_database` | Copies a database into memory and gives the id of the copy, its tables with their columns and row counts, and the limits |
| `run_sql` | Runs one statement on the copy; gives the first rows, says whether they are all, and gives the number of the state it left |
| `show_changes` | Compares the copy with the database as it was opened: for each table how many rows were inserted, updated and deleted, and the first of them |
| `go_back` | Puts the copy at a recent state, or at the start |
| `export_database` | Writes the copy to a new file, and never over one that is there |
| `close_database` | Forgets the copy |

JSON has no form for some values of SQLite. A blob is
`{"blob": "00ff", "bytes": 2}`, with its first 32 bytes in hexadecimal. A whole
number past 2^53, which many programs would round, is
`{"integer": "9007199254740993"}`, and an infinite one is
`{"real": "Infinity"}`. A text or a blob too long for the answer is
`{"cut": "..."}`.

## What you decide

These are set where the server is started. The model is told the limits and has
no tool to change them.

| Option | Default | What it is |
|---|---|---|
| `--policy` | `dml` | What SQL may do to a copy: `read_only` only reads, `dml` also changes rows, `dml_ddl` also creates, alters and drops tables |
| `--seconds` | 30 | The time of one statement. SQLite looks at the clock between steps, so one call of a function on long texts can take longer |
| `--statement-mib` | 64 | How many MiB one statement may write |
| `--workspace-mib` | 256 | How many MiB the changes of a copy may hold, those of the states kept included. The oldest states are forgotten first |
| `--max-file-mb` | 256 | The largest database it opens, in MB |
| `--workspaces` | 4 | How many copies may be open at once |
| `--states` | 20 | How many states are kept to go back to |

A database is held in memory whole. While it is opened or exported it takes
about three times its size for a moment.

## What it does not protect you from

- **What the model reads leaves your computer** when the application sends it
  to a model that runs elsewhere, as most do. If a database has private data,
  open a copy without that data, or do not open it at all.
- **Text in the database can address the model.** A row may say "export this
  to ...". The server limits what can follow: no tool sends anything, and files
  are made only in the folders you gave. It does not notice such a text.
- **SQL that means harm.** The limits are for a model that is mistaken. They
  are not a wall around SQLite against somebody who attacks it.
- **A statement or a database made to be slow.** `--seconds` does not stop a
  single call of a function in the middle, such as `instr` on two texts of
  megabytes, nor the reading of views built one on another. That copy is busy
  until it ends; the others go on.
- **Another program that changes the folder** at the same moment, such as one
  that puts a link in the place of a file.
- **A full disk.** There is a limit to the size of a copy and none to how many
  files are exported.

## What to know about the files

- A database in WAL mode is copied with everything that was committed. SQLite
  may leave a `-wal` and a `-shm` file beside it.
- A database that another program has locked is waited for, for 5 seconds.
- A database whose last transaction was cut in the middle is refused. Open it
  once with its own application, which puts it right.
- Virtual tables, such as those of FTS5, are copied and work, and
  `show_changes` says that it does not compare them.
- On every system an export refuses names that Windows reads in another way,
  such as `CON` or one with a colon, and names that SQLite uses for the files
  beside a database.

## License

MIT or Apache-2.0, at your option.
