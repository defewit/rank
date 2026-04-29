# Rank

Image ranking app for pairwise contests.

## Run

Create contest directories under `contests/`; each directory name is the shareable URL path.

```sh
mkdir -p contests/contest123
# add images to contests/contest123
nix develop -c cargo run
```

Open `http://127.0.0.1:3000/contest123`.

## Configuration

- `CONTESTS_DIR`: directory containing contest subdirectories, default `./contests`
- `DATABASE_URL`: SQLite database path, default `./rank.db`
- `BIND_ADDR`: bind address, default `127.0.0.1:3000`

