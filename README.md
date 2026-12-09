# f.orga

Modular administration software for small and medium-sized volunteer fire brigades: incident reports, master data, training, respiratory protection, equipment, compensation, cost recovery and promotions. Each topic is a module with its own backend crate and frontend that the shell loads at runtime. The user interface is available in German and English.

Tech stack: Rust (axum, sqlx) + PostgreSQL for the server, Nx monorepo with React + Vite + Module Federation + Mantine and i18next for the frontend.

```bash
pnpm install
docker compose -f docker/compose.dev.yml up -d
pnpm run dev:server   # Rust server on http://localhost:3000 (cargo run, values from apps/server/.env)
pnpm run dev          # shell and module frontends, http://localhost:4200
pnpm run check        # lint, typecheck, unit and integration tests (Rust and TypeScript), build
```

The documentation is written in German:

- Overview: [`dokumentation/`](dokumentation/README.md)
- User manual: [GitHub Wiki](https://github.com/stixx200/f.orga/wiki)
- Development: [`dokumentation/technik/entwicklung.md`](dokumentation/technik/entwicklung.md) (incl. [release](dokumentation/technik/entwicklung.md#release))
- Operations: [`dokumentation/technik/betrieb.md`](dokumentation/technik/betrieb.md) (image tags `:main` / `:X.Y.Z`)
- Glossary German ↔ code terms: [`dokumentation/technik/glossar.md`](dokumentation/technik/glossar.md)
