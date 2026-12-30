"""A server that lets a model work on copies, in memory, of SQLite databases.

`workspaces` is what the tools do, `files` is what reaches the disk and
`values` is how a value of SQLite is written in JSON. None of the three knows
of the protocol by which a model calls them: that is `server`, the one module
that needs the MCP SDK.
"""

__version__ = "0.1.0"
