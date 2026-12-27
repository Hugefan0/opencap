# 0024. The configuration is in a database, `opentag.db`

- Status: Accepted
- Date: 2026-12-27
- Deciders: owner (the database, and that nobody edits it directly), technical lead (the rest)
- Amends: ADR-0013 (`project.json` and `node.yaml` stay as the documents, and are no longer the files the engine works on)

## Context
The project was one JSON file. Every edit read, checked and wrote all of it: adding one tag to a project of 200,000 tags took 1.5 s. One
copy of the version before (`.bak`) was all the history there was. And anybody who could open the file could change it, write
grants included, without a trace. The owner asked for a database, for speed and so that no one edits the configuration directly.

## Decision
1. **One SQLite database in the configuration folder, `opentag.db`,** holds the project, the settings of the node with the text they are written in, and
   the last 500 versions. SQLite is in the engine already, needs no server and is one file.
2. **A version is a tree of hashes.** Each device, the rest of its channel, and every other part of the project is an object under the hash of its content; a
   version names the root. An edit writes the objects that changed, versions share the others, and two versions are compared by their hashes.
   The revision of the API (`If-Match`) comes from the root.
3. **Every save is a transaction.** It is checked as the engine would load it first. The journal is the rollback journal and not WAL, so there is one file
   to copy while nothing runs. A save that the power cut off is taken back by whoever opens the file next, also to read.
4. **The engine refuses content that does not fit its hash,** and `opentag-engine config repair` goes back to the newest version that does.
5. **JSON and YAML are for bringing in and taking out:** `opentag-engine config import` and `export`, the page History, and the first start, which moves the
   files of version 2 into the database and keeps them as `*.imported`. A folder that cannot be written is read as files.
6. **The command line can do everything,** because whoever may write the file could do it anyway. The API locks the settings that reach beyond
   the project (D-762).
7. **Not in it:** accounts and roles, secrets, scripts and the audit log.

## Alternatives considered
- **PostgreSQL or another server.** Something more to install and keep running beside every PLC gateway.
- **Tables for channels, devices and tags.** The schema of the project would exist twice, and each new key would need a migration.
  Every reader needs the whole project anyway.
- **One row with the whole document.** Simple, and as slow as the file.
- **Encryption or a signature.** The key would have to be on the same computer, in reach of the same person.

## Consequences
- Measured with a release build and 200,000 tags: adding a tag 0.04 s (before 1.53 s), a reload 0.7 s (before 1.2 s), the first start with the move 1.4 s. The very
  first edit after an import takes 2 s once. The database is 31 MB.
- Tools that edited `project.json` in place have to use `config import`, or the API.
- The hashes find a change by accident or with another program. They do not stop an administrator of the computer who makes them anew.

## Revisit when
A site wants to manage many nodes from one place, or permissions for a part of a project are asked for.
