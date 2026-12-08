#!/usr/bin/env python3
"""Normalises the output of `pg_dump --schema-only` (stdin) for the Rust baseline and for schema comparisons.

  schema-normalize.py baseline   cleaned, in dump order (dependency safe): the content of migrations/0001_baseline.sql
  schema-normalize.py compare    cleaned and sorted statement by statement: two schemas that are equal give equal output

Removed in both modes: psql meta commands (\\restrict, \\unrestrict), the session settings of the dump header
(SET ..., set_config('search_path', ...): the statements are fully qualified), comments, owners and privileges (ALTER ... OWNER TO,
GRANT, REVOKE), and the bookkeeping tables of the
migrators (public.forga_migrations of the Node server, public.forga_schema_migrations of the Rust server).
"""
import re
import sys

BOOKKEEPING = re.compile(r"\bpublic\.forga_(schema_)?migrations(_id_seq)?\b")
# Owners and privileges are no structure: a dump taken without --no-owner/--no-privileges (the production dump) carries
# them, and on a database the application role creates everything belongs to that role anyway.
OWNERSHIP = re.compile(r"^(ALTER\b.*\bOWNER TO\b|GRANT\b|REVOKE\b|ALTER DEFAULT PRIVILEGES\b)", re.DOTALL)


def statements(text: str) -> list[str]:
    lines = []
    for line in text.splitlines():
        if line.startswith("\\") or line.startswith("--"):
            continue
        lines.append(line)
    body = "\n".join(lines)
    out, current, in_dollar = [], [], False
    for line in body.splitlines():
        current.append(line)
        if "$$" in line and line.count("$$") % 2 == 1:
            in_dollar = not in_dollar
        if not in_dollar and line.rstrip().endswith(";"):
            out.append("\n".join(current).strip())
            current = []
    rest = "\n".join(current).strip()
    if rest:
        out.append(rest)
    return [s for s in out if s]


def keep(statement: str) -> bool:
    if statement.startswith("SET ") or "set_config(" in statement:
        return False
    if OWNERSHIP.match(statement):
        return False
    return not BOOKKEEPING.search(statement)


def main() -> None:
    mode = sys.argv[1] if len(sys.argv) > 1 else "baseline"
    kept = [s for s in statements(sys.stdin.read()) if keep(s)]
    if mode == "compare":
        kept = sorted(kept)
    sys.stdout.write("\n\n".join(kept) + "\n")


if __name__ == "__main__":
    main()
