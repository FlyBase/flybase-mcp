# Deploying the FlyBase MCP server

The server is one Rust binary, `flybase-mcp`, packaged as a container. It reads a database on a dedicated
PostgreSQL 16 server (`chado-mcp`), restored from a FlyBase release dump, and serves the Model Context
Protocol over Streamable HTTP at `/mcp`. The public endpoint is `https://mcp.flybase.org/mcp`.

Private-side handoff: [handoff-private-side.md](handoff-private-side.md) is the checklist for what the hosting
side provides (database, runtime role, release runbook step, proxy and CDN requirements, BLAST job API).

## Environment

All variables are required unless marked optional.

| Variable | Example | Notes |
|---|---|---|
| `FLYBASE_MCP_BIND` | `127.0.0.1:7200` | Listen address. The image sets `0.0.0.0:7200`. |
| `FLYBASE_MCP_PUBLIC_URL` | `https://mcp.flybase.org` | Sets the allowed `Host` and `Origin` values for `/mcp`. |
| `FLYBASE_RELEASE` | `FB2026_03` | Reported in every result and in `/health`. Chado has no release marker, so set it per load. |
| `FLYBASE_MCP_RELEASE_TERMS_PATH` | `/data/release-terms.json` | Optional. Read-only vocabulary term history, FBbi and ChEBI reports, and chemical roles matching `FLYBASE_RELEASE`. See [Imaging Methods and ChEBI term reports](../mcp/README.md#imaging-methods-and-chebi-term-reports) for export and installation. |
| `FLYBASE_MCP_CYTO_CATALOG_DIR` | `/data/cytosearch/regions` | Optional. Read-only native CytoSearch catalog directory for `mapping_source`, matching `FLYBASE_RELEASE`. See [Cytological mapping sources](../mcp/README.md#cytological-mapping-sources). |
| `FLYBASE_MCP_RELEASE_IMAGES_PATH` | `/data/release-images.json` | Optional. Read-only FBim report projection matching `FLYBASE_RELEASE`. See [Image reports](../mcp/README.md#image-reports) for export and installation. |
| `FLYBASE_MCP_RECORD_XREFS_DIR` | `/data/record-cross-references` | Optional. Read-only FlyBase website catalogs and report membership for `batch_download` record cross-references. See [Record cross-reference catalogs](#record-cross-reference-catalogs). |
| `FLYBASE_MCP_REFERENCE_RIS_PATH` | `/data/reference-ris.sqlite` | Optional. Release-matched citations for `export_reference_citations`. See [Citation Manager RIS](#citation-manager-ris). |
| `FLYBASE_MCP_INTERACTION_NETWORK_PATH` | `/data/interaction-network.sqlite` | Optional. Release-matched Interaction Browser edges for `interaction_network`. See [Interaction Browser networks](#interaction-browser-networks). |
| `FLYBASE_MCP_PRECOMPUTED_PATH` | `/data/precomputed.sqlite` | Optional. Read-only, release-matched index for Batch Download files. See [Precomputed files](#precomputed-files). |
| `FLYBASE_MCP_RNASEQ_REGION_DIR` | `/data/rnaseq-region` | Optional directory containing the release's regional RNA-seq index and two signal catalogs. See [Regional RNA-seq data](#regional-rna-seq-data). |
| `FLYBASE_MCP_BULK_SEQUENCE_PATH` | `/data/bulk-sequence.sqlite` | Optional release index for bulk FASTA requests. See [Bulk FASTA data](#bulk-fasta-data). |
| `FLYBASE_MCP_CURATED_EXPRESSION_PATH` | `/data/curated-expression.sqlite` | Optional release index for the gene report’s `expression` section. See [Curated gene expression](#curated-gene-expression). |
| `FLYBASE_MCP_QUANTITATIVE_EXPRESSION_PATH` | `/data/quantitative-expression.sqlite` | Optional release index for classic FlyAtlas microarray, Knoblich and the five FlyAtlas2/modENCODE RNA-seq profiles. |
| `FLYBASE_MCP_EXPRESSION_BARGRAPHS_PATH` | `/data/expression-bargraphs.sqlite` | Optional release projection for the quantitative Fly Cell Atlas and four microRNA profiles. |
| `FLYBASE_MCP_EXPRESSION_WIDGETS_PATH` | `/data/expression-widgets.sqlite` | Optional website widget index for disease and expression summary ribbons and developmental proteome. |
| `FLYBASE_MCP_CAPABILITY_INDEX_DIR` | `/data/capability-index` | Optional. Read-only sealed capability discovery directory (`manifest.json`, `catalog.json`, `vectors.f32`, local ONNX model, and `tokenizer.json`) matching `FLYBASE_RELEASE` for `find_capabilities`. See [Capability discovery](#capability-discovery). |
| `ORT_DYLIB_PATH` | `/usr/local/lib/libonnxruntime.so` | Optional. Path or soname of the ONNX Runtime shared library used for local in-process embeddings in `find_capabilities`. The container image bundles SHA-256-verified ONNX Runtime 1.32.0 and sets this automatically. |
| `CHADO_URL` | `postgres://flybase_mcp:<secret>@chado-mcp:5432/flybase` | Runtime role for `serve`; the owner role for `migrate`. |
| `CHADO_POOL_SIZE` | `32` | Optional, default 32. Keep it below the role's connection limit. |
| `BLAST_BASE_URL` | `http://blast-jobs:8800` | Optional. Base URL of the private BLAST job API (see `docs/handoff-private-side.md` for the contract, and `docs/blast-jobs.md` for the service in this repository that implements it). The private BLAST client requires `http://`. An `https://` value is rejected at startup (logged, BLAST tools then answer as unconfigured). Unset: BLAST tools answer `backend_unavailable` and `/health` reports `blast: unconfigured`. |
| `BLAST_SERVICE_TOKEN` | `<secret>` | Optional. Bearer token the BLAST API expects. A URL without a token is allowed and logged at warn. Never logged or returned. |
| `FLYBASE_WEBSITE_SEARCH_SOCKET` | `/run/flybase-website/search.sock` | Optional absolute path to a protected, same-host Unix socket for homolog searches. Mount its directory read-only only into the authorized workload. The receiver must restrict access and support the homolog search operation. A failed socket request returns a backend error. Omit the variable for public HTTPS. Restart the service after changing the path. |
| `WIKI_BASE_URL` | `http://<wiki-private-ip>/` | Optional. Root of the FlyBase wiki's MediaWiki install on a private path; requests go to `<base>api.php` (GET only). Must be `http://`; an `https://` value is rejected at startup (logged, wiki tools then answer as unconfigured). Unset or empty: `search_wiki` and `get_wiki_page` answer `backend_unavailable` and `/health` reports `wiki: unconfigured`. Public links in results always point at `https://wiki.flybase.org/wiki/`. Wiki results are held in the response cache for up to 6 h, so a wiki edit can take that long to show up. |
| `WIKI_HOST_HEADER` | `wiki.flybase.org` | Optional, default `wiki.flybase.org`. Sent as `Host` on every wiki request so the origin answers as the public site. |
| `FLYBASE_MCP_RESPONSE_CACHE_MB` | `256` | Optional. Response cache bound in MiB; 0 disables it. |
| `SENTRY_DSN` | `https://<key>@glitchtip.internal/1` | Optional. Sentry-compatible DSN (GlitchTip or Sentry) for strictly scrubbed unexpected server faults. Unset or empty disables error capture. Never logged. |
| `SENTRY_ENVIRONMENT` | `production` | Optional, default `production`. Environment tag attached to scrubbed error events when `SENTRY_DSN` is set. |
| `RUST_LOG` | `info` | Log filter. The image sets `info`. An un-overridable `INFO` ceiling is enforced on `rmcp`, `tokio_postgres`, and `tokenizers` so tool arguments, SQL bind parameters, BLAST job tokens, and discovery queries are never logged even when `RUST_LOG=debug` or `trace` is set. |

`migrate` loads the same configuration as `serve`, so the bind, public URL, and release variables must be
set for it too. Secrets come from the environment at deploy time and never belong in the repository.

## Record cross-reference catalogs

Use the website's release-matched `maps.sqlite` and `relationship-index.sqlite`.
Place both in `FLYBASE_MCP_RECORD_XREFS_DIR` with the `general`, `references`, and
`stock_objects` files under `relationship-sources/`, using the relative paths
in the relationship index's `sources` metadata. Mount this directory read-only.

From the same website release's MariaDB reporting database, export the three report ID lists
used for exact stock, cell line and dataset membership. Run the command against the release
database with read-only access. The MCP server reads the exported file from the catalog directory.

```sh
(
  set -eu
  : "${FLYBASE_MCP_RECORD_XREFS_DIR:?}" "${FLYBASE_RELEASE:?}"
  output=$(mktemp "$FLYBASE_MCP_RECORD_XREFS_DIR/.report-membership.XXXXXXXX")
  trap 'rm -f -- "$output"' EXIT
  trap 'exit 1' HUP INT TERM
  mariadb --batch --raw --skip-column-names "$FLYBASE_RELEASE" \
    < scripts/export_record_xref_membership.sql > "$output"
  chmod 0444 "$output"
  mv -f -- "$output" "$FLYBASE_MCP_RECORD_XREFS_DIR/report-membership.tsv"
)
```

Startup checks the release and relevant counts of both indexes, validates the membership file,
and verifies the three catalog file sizes and SHA-256 hashes. Allow time to read those files
before declaring the server ready. A configured directory with missing, incomplete, or
incompatible assets prevents the server from starting. When the variable is unset, cross-reference calls return
`backend_unavailable` and the report-field mode remains available.

## Citation Manager RIS

Run `python3 scripts/build_reference_ris.py --help` with Python 3.11 or newer.
Supply the release's FlyMart SQL dump, its verified SHA-256, and the expected
publication and author row counts from the release manifest. The builder reads
the two citation source tables and writes a sealed SQLite file.
Stage the completed file by its printed size and SHA-256, then bind-mount it
read-only at `FLYBASE_MCP_REFERENCE_RIS_PATH`. The server checks the release,
schema and record count at startup.

## Interaction Browser networks

Run `python3 scripts/build_interaction_network.py --help` with Python 3.11 or
newer and Perl's `DB_File` module. Supply the matching website release's
`interactions.cat`, `interactions_genes_filter.bdbhash`, general cross-reference
catalog and `maps.sqlite`. Use the verified SHA-256 for each source and the
release's expected statement and allowlist counts.

Stage the output using its printed size and SHA-256. Mount it read-only at
`FLYBASE_MCP_INTERACTION_NETWORK_PATH`. The server checks its schema, release,
source metadata and table counts at startup. Restart with a matching index on
each FlyBase release. Schema 2 indexes support phenotype feature filtering and
schema 1 indexes support unfiltered graphs. When the path is unset,
`interaction_network` reports `backend_unavailable` for graph requests and
`available: false` in its options.

## Precomputed files

Build the index with Python 3 from the website's release downloads, its
`download-manifest.json`, and its release Batch Download lookup directory.

```sh
python3 scripts/build_precomputed.py \
  --release "$FLYBASE_RELEASE" \
  --downloads /path/to/release-downloads \
  --manifest /path/to/download-manifest.json \
  --batch /path/to/query/batch \
  --output /path/to/precomputed.sqlite
```

The lookup directory contains `batch-aliases.sqlite`, its
`batch-aliases.json` manifest, `batch-external.json`, and the sources named
in that manifest. The builder checks source hashes and writes a SQLite index
atomically. Mount the completed file read-only at `FLYBASE_MCP_PRECOMPUTED_PATH`.
Build a new file when the release changes and restart the service to load it.
Configure the release-matched record cross-reference catalogs to enable exact
symbol, synonym, and external identifier lookup.

An unset index path leaves the precomputed mode unavailable and its options
list empty. An incompatible or unreadable configured index fails startup.

## Gene expression profiles, ribbons and proteome

Use the full-release `expression.sqlite` and `widgets.sqlite` from the website
build serving the same `FLYBASE_RELEASE`. Mount immutable standalone copies
read-only at the paths configured above. Both require schema 1, the matching
release, full-release scope and a completion marker. Check the source digests,
available disk space and absence of SQLite sidecars before staging. Stage each
artifact with `scripts/stage_release_file.py`, as described below. The
testis-specificity score comes directly from the release's Chado database.

Request one of the following optional gene sections with `get_report`.

| Section | Returned data |
|---|---|
| `flyatlas2` | FlyAtlas2 anatomical samples, FPKM values and expression bins in plot order |
| `modencode_development`, `modencode_tissues`, `modencode_cell_lines`, `modencode_treatments` | modENCODE samples and RPKM values selected for each website plot |
| `developmental_proteome` | Life-cycle and embryogenesis time points, parent project, raw LFQ abundance and associated stages |
| `expression_ribbon_anatomy`, `expression_ribbon_flycellatlas` | Ordered categories, annotation counts where supplied and associated descendant terms |
| `expression_ribbon_stages` | Ordered developmental categories and their displayed expression bins |
| `disease_ribbon_all`, `disease_ribbon_infection`, `disease_ribbon_anatomical_entity`, `disease_ribbon_proliferation`, `disease_ribbon_other` | Ordered Disease Ontology categories, distinct descendant terms and counts by category |
| `testis_specificity` | Published score, library ID and reference ID, or JSON null when the gene has no score |

For the full Notch FlyAtlas2 profile in one call, use
`{"id":"FBgn0004647","sections":["flyatlas2"],"limit_per_section":100}`.
For longer lists, request the section alone and continue with its
`next_offset`. A returned zero is a measured or displayed value. A gene
with no profile measurements returns an empty list. Empty ribbons can retain
the website's category headings. When an index path is unset, its sections return `backend_unavailable`.
A missing, unreadable or incompatible configured index fails startup. The treatment plot follows the website's display list. The
release's bulk RPKM file and RNA-seq search tools can include other samples.

## Curated gene expression

Build the index with Python 3 and `lxml` from the release’s compiled gene reports.
Supply a trusted JSON source manifest with `release`, the archive length in `bytes`
(as reported by `wc -c < FBgn.zip`), and the lowercase hex `sha256` of that archive. On a native website release, use the
`source_sha256` for `FBgn.zip` in `report-catalog.json`. Verify that catalog’s
digest against `artifact_sha256` in the matching release’s `preview-scope.json`.

```sh
python3 scripts/build_curated_expression.py --release "$FLYBASE_RELEASE" \
  --archive "$website_release/data/xslate/FBgn.zip" --source-manifest "$manifest" \
  --output curated-expression.sqlite
```

Stage the completed file with the capacity check
below and mount it read-only at `FLYBASE_MCP_CURATED_EXPRESSION_PATH`. Check the host
source for SQLite `-wal`, `-shm`, and `-journal` sidecars before mounting an individual
file. Keep the index immutable while the server runs. Startup verifies the schema version,
release, and completed-build marker.

When the index is unconfigured or a gene has no compiled report, requesting `expression`
returns a section-level `backend_unavailable` alongside any other requested sections.
A covered gene with no curated expression returns an empty page.

## Bulk FASTA data

Build the index offline with Python 3.11+, SQLite and the release's version
of NCBI `blastdbcmd`. Use the matching website Sequence Downloader manifest,
offset catalog and data root. The command validates input files against their
release checksums and indexes the Dmel gene, transcript and protein databases
and chromosome FASTA. Use an offline data root containing only manifest-listed
BLAST files for those databases. The builder publishes a read-only SQLite file.

```bash
sqlite3 -readonly "$offsets_database" 'SELECT json_group_object(key,value) FROM metadata' > offsets-metadata.json
python3 scripts/build_bulk_sequence.py --root "$sequence_data_root" \
  --manifest "$sequence_manifest" --catalog-metadata offsets-metadata.json \
  --release "$FLYBASE_RELEASE" --output bulk-sequence.sqlite
```

Stage the completed index using the capacity check below. Mount it read-only at
`FLYBASE_MCP_BULK_SEQUENCE_PATH`. Single-ID and single-region lookups use the
existing database.

## Regional RNA-seq data

Mount the website release's `rnaseq-expression.sqlite`, `rna-celniker_wiggle.cat`
and `rna-tissues_stranded.cat` read-only under `FLYBASE_MCP_RNASEQ_REGION_DIR`.
Before rollout, compare each file's SHA-256 with its entry in the website
artifact manifest (`preview-scope.json`, under `artifact_sha256`). The index
must be a sealed rollback-mode SQLite file. Check the source directory for
`-journal`, `-wal`, and `-shm` sidecars before mounting the individual files.
Keep the release files immutable while the server is running. At startup the
server checks the seal and verifies that the index matches the configured release.

To enable the cell-line and treatment series, build the supplemental index
from the matching website release with Python 3.11+ and Perl's DB_File module.

```sh
python3 scripts/build_region_signal_index.py --release FB2026_03 \
  --topoview "$site/data/TopoView" \
  --track-config "$site/htdocs/jbrowse/conf/dmel/dmel-rnaseq.conf" \
  --output "$staging/rnaseq-region-extra.sqlite" > "$staging/region-extra-manifest.json"
```

The builder reads the displayed strand-specific sample keys from each published
track and exports their native byte offsets. Copy
`modencode_cell_lines_stranded_linear/data.cat` and
`modencode_treatments_stranded_linear/data.cat` from the same TopoView directory
as `rna-cell_lines_stranded.cat` and `rna-treatments_stranded.cat`. Verify their
SHA-256 values and the index SHA-256 against the generated manifest. Mount the
three sealed files read-only alongside the original files. A server with just
the original bundle continues to serve developmental and tissue datasets.

To serve capped transcript 5′-end signals and the native track download catalog,
build the start-site index with the sample metadata for the same FlyBase release.

```sh
python3 scripts/build_region_signal_index.py --release FB2026_03 --group start-sites \
  --topoview "$site/data/TopoView" \
  --track-config "$site/htdocs/jbrowse/conf/dmel/dmel-rnaseq.conf" \
  --reference-index "$site/data/jbrowse/data/json/dmel/fasta/dmel-all-chromosome.fa.gz.fai" \
  --native-catalog mcp/data/regional_signal_tracks.FB2026_03.json \
  --output "$staging/rnaseq-region-starts.sqlite" > "$staging/region-starts-manifest.json"
```

Stage `rampage_tss_linear/data.cat` as `rna-rampage_tss.cat` and
`machibase_tss_cage_linear/data.cat` as `rna-machibase_tss.cat`. Check their
SHA-256 values and the index digest against the manifest, then mount the three
files read-only alongside the original region data. For a new release,
check archive membership, units and track samples before supplying its catalog.
The builder checks each native selector and sample group against the website configuration.

## Staging a release file

The sender commands use Bash and GNU coreutils. The receiving host needs Linux,
Python 3.9 or later, and a mounted filesystem with `O_TMPFILE` support.
Use `scripts/stage_release_file.py` on the destination host when transferring a
release index. The receiver checks the mounted volume's current usage, including
retained rollback files, and the incoming **uncompressed** size. It refuses a
projected utilization of 85% or higher. Stage into an existing directory and use
a new filename or release directory for each version.

With the script installed on the destination's PATH as `stage_release_file.py`,
set `asset` to the local file, `host` to the SSH alias, `volume` to the remote
mount point, and `destination` to the new remote pathname. This example uses
Bash on the client and as the remote login shell.

```bash
set -euo pipefail
bytes=$(stat -Lc %s -- "$asset")
digest=$(sha256sum < "$asset" | cut -d' ' -f1)
printf -v receiver '%q ' stage_release_file.py "$volume" "$destination" "$bytes" "$digest"
ssh -n "$host" "$receiver --check-only"
ssh "$host" "$receiver" < "$asset"
```

The receiver serializes cooperating uploads on the volume and rechecks capacity
before reading the stream. It writes one temporary copy and publishes a read-only
file only after validating its length and SHA-256.

## Build the image

    docker build -t flybase-mcp mcp

The build stage uses `rust:1.92-bookworm`; the runtime stage is `debian:trixie-slim` with SHA-256-verified ONNX Runtime 1.32.0, running as an
unprivileged `flybase` user (uid 10001). The image exposes 7200 and its `HEALTHCHECK` polls `/health`.
`deploy/docker-compose.sample.yml` is a sample service; publish the port on loopback only.

## Prepare the database

1. Restore the release dump into an empty database on the `chado-mcp` server as its owner role.
2. Create the runtime role once per cluster (roles survive a database rebuild):

   ```sql
   create role flybase_mcp login password '<secret>' connection limit 40;
   ```

3. Apply the migrations as the owner role. They are idempotent and run in numeric order:

   ```bash
   docker run --rm \
     -e FLYBASE_MCP_PUBLIC_URL=https://mcp.flybase.org -e FLYBASE_RELEASE=FB2026_03 \
     -e CHADO_URL='postgres://<owner>:<secret>@chado-mcp:5432/flybase' \
     flybase-mcp migrate
   ```

   The migrations create schema `mcp` (name index, cvterm closure, band coordinates, and, in `005_rnaseq`,
   the RNA-seq expression, dataset, and matrix tables, which take about 25 to 30 s on a full restore), add
   `pg_trgm` and trigram indexes, and run `007_grants`, which gives `flybase_mcp` `SELECT` and `EXECUTE` on what
   the server reads. `008_located_feature` then builds the window-query table and grants it itself. Each one is
   recorded in `mcp.migration_log` with the crate version and release.
   Rebuilding the derived tables takes a few minutes on a full load when the data is in cache; on a host that has
   just restored the dump (cold page cache, Postgres memory-capped) `008_located_feature` alone scanned
   `featureloc` and `feature` for about 40 minutes. Budget up to an hour for `migrate` right after a restore; the
   previous server keeps serving while it runs.

   Download `precomputed_files/orthologs/dmel_human_orthologs_disease_fb_<release>.tsv.gz` from the release
   FTP and run `flybase-mcp migrate --diopt <path>`; without it `get_orthologs` still works (scores from
   chado) but has no OMIM phenotypes.

4. Start `serve` with the runtime role. At startup the server checks that the role can read every relation
   its queries use and that every migration in the binary is logged. It refuses to start otherwise, so a
   load that skipped `migrate` fails at deploy rather than at query time.

Each pooled connection sets `default_transaction_read_only = on`, a 10 s `statement_timeout`, and a
`search_path` starting with `mcp`. The server has no write path.

For each release: restore the dump, run `migrate`, bump `FLYBASE_RELEASE`, redeploy, and run the live and
conformance test suites against the new database. The calls in [examples.md](examples.md) make a quick manual
spot check after a redeploy; their quoted IDs and counts are from FB2026_03, so expect counts to move.

The integration tests apply migrations only when the startup check fails, or when `FLYBASE_TEST_MIGRATE=1`
asks for a rebuild. Rebuilding takes exclusive locks, so do not point a test run with that flag at a
database serving traffic.

## HTTP routes

| Route | Purpose | Exposure |
|---|---|---|
| `/mcp` | MCP Streamable HTTP endpoint | Public, behind nginx |
| `/health` | Liveness and readiness JSON | Loopback only |
| `/metrics` | Prometheus text | Loopback only |

The MCP service runs stateless: it issues no `Mcp-Session-Id`, keeps no per-client state, and answers each
JSON-RPC POST with `application/json` rather than an event stream. Any replica can serve any request, so no
sticky sessions are needed. Request bodies are capped at 1 MiB.

`/health` returns:

```json
{"status": "ok", "server": "flybase-mcp", "server_version": "1.0.0", "release": "FB2026_03", "database": "ok", "migrations": "ok",
 "pool": {"size": 4, "available": 3}, "blast": "unconfigured", "wiki": "unconfigured", "discovery": "ok",
 "caches": {"response": {"entries": 12, "bytes": 48213}, "rnaseq_matrix": [{"dataset": "FlyAtlas2", "genes": 16608, "bytes": 3271000}], "blast_jobs": 0}}
```

- `database` is `ok` when a trivial query succeeds and `error` otherwise. When the database checks run past
  3 s, `database` reads `error` even if the trivial query itself succeeded.
- `migrations` is `ok` when every migration in the binary is recorded in `mcp.migration_log`, `missing: <names>`
  when some are not, `error` when the log cannot be read, and `timeout` when the database checks run past 3 s.
- `blast` is `unconfigured` (no `BLAST_BASE_URL`), `ok`, or `unreachable` (the BLAST API's health route did not
  answer success within 2 s).
- `wiki` is `unconfigured` (no `WIKI_BASE_URL`), `ok`, or `unreachable` (the wiki's `siteinfo` request did not
  answer with JSON within 2 s).
- `discovery` is `unconfigured` (no `FLYBASE_MCP_CAPABILITY_INDEX_DIR`), `ok` (sealed hybrid index with ONNX embeddings loaded), or `bm25_only` (sealed lexical-only index loaded).
- `status` is `ok` only when `database` and `migrations` are both `ok`, and `degraded` otherwise. BLAST,
  wiki, and discovery configuration never change `status`, because every other tool keeps working without them.
- `pool` reports the open and idle connections.
- `caches` reports the response cache's entries and weighted bytes (structured JSON is counted four times, so
  `bytes` is the figure the cache bound applies to, not the heap size), each loaded RNA-seq matrix, and the
  number of BLAST jobs whose tokens are held.

The database checks and the BLAST and wiki probes run concurrently, so the route answers within about 3 s even when a
backend hangs; the image's `HEALTHCHECK` allows 10 s. The route always answers 200, so check `status`.

`/metrics` carries `flybase_mcp_build_info` (labels `version`, `data_release`),
`flybase_mcp_tool_calls_total` (labels `tool`, `outcome`, where outcome is `ok` or an
error code), the `flybase_mcp_tool_duration_seconds` histogram (label `tool`),
`flybase_mcp_tool_responses_total` (labels `tool`, `flag`, where flag is `truncated` or `partial`),
`flybase_mcp_report_section_errors_total` (labels `report_type`, `section`, `error`),
`flybase_mcp_protocol_errors_total` (labels `kind`, `tool`, counting `unknown_tool`, `invalid_params`,
`bad_request`, and `internal_error` rejections), `flybase_mcp_invalid_input_total` (labels `tool`, `arg`,
counting handler `invalid_input` rejections by compile-time schema parameter name — never caller values),
`flybase_mcp_invalid_params_total` (labels `tool`, `reason`, `arg`, counting serde parameter rejections by
bounded category `unknown_field` / `missing_field` / `wrong_type` / `unknown_variant` / `unmatched_variant` /
`other`, with `arg` allowlisted strictly to registered schema properties on `missing_field` else `unknown`),
`flybase_mcp_client_initializations_total` (labels `client_family`,
`client_version`, `protocol_version` — strictly allowlisted/coarse),
`flybase_mcp_http_responses_total` (labels `route`, `status` with bounded route buckets),
`flybase_mcp_discovery_calls_total` (labels `mode`, `status` — hybrid/lexical discovery outcomes),
`flybase_mcp_cache_events_total` (labels `cache`, `event`, where event is `hit` or `miss`), and
`flybase_mcp_rnaseq_matrix_loads_total` (label `dataset`). The miss counter counts callers, not computations:
identical concurrent calls share one computation but each logs a miss.

## Caches

The response cache holds up to 256 MiB of tool results (`FLYBASE_MCP_RESPONSE_CACHE_MB`) for 6 h. It lives in
process memory and is emptied by a restart; a release bump restarts the process, so no result outlives its
release. Each RNA-seq matrix is loaded per dataset on first use (about 3 MB each) and kept for the life of the
process. Both are reported in `/health`.

Reloading chado under the same `FLYBASE_RELEASE` without a restart serves the old results for up to 6 h.
Restart the container after any database reload.

Plan container memory for the response cache bound plus roughly 200 MB: the five RNA-seq matrices (about
12 MB together), the BLAST token table, and the JSON copies made when a cached result is served. When
`FLYBASE_MCP_CAPABILITY_INDEX_DIR` is configured with a local ONNX embedding model (such as
`BAAI/bge-base-en-v1.5`), budget at least 2 GiB of container memory to leave comfortable headroom for the
in-process ONNX Runtime session alongside the response cache. Do not set a compose memory limit below that.

BLAST job tokens live in process memory for 24 h. A restart, or a second replica without sticky routing, makes
in-flight jobs read as `not_found` through the MCP tools, while their public result pages on flybase.org still
work. One replica is the supported deployment.

## nginx

- Proxy only `/mcp` to the container. Do not route `/health` or `/metrics` publicly; scrape them on loopback.
- Forward the original `Host` header (`proxy_set_header Host $host;`). The server rejects any `/mcp` request
  whose host is not the public URL's host, `localhost`, or `127.0.0.1`, as protection against DNS rebinding.
  A request that sends an `Origin` header must match the origin of `FLYBASE_MCP_PUBLIC_URL`; requests
  without one, as most MCP clients send, pass.
- Responses are plain JSON, so default proxy buffering is fine. Set `proxy_read_timeout` above 60 s to
  cover the slowest tools.

```nginx
location /mcp {
    proxy_pass http://127.0.0.1:7200;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_read_timeout 90s;
}
```

Per-client rate limits belong at the edge (WAF or CDN). Inside the server, global semaphores bound
concurrent database work regardless of how many clients connect; a call that cannot get a permit within 5 s
fails with a "busy" error the client may retry.

Window queries (`map_features`, `cytosearch`) read `mcp.located_feature`, a derived table built by migration
`008_located_feature` that holds every non-obsolete feature on a golden-path arm except computed alignments
(type `match`), with its species, arm, type, and coordinates. The migration rebuilds it on every release load,
so `migrate` must run after each restore. On a full release restore it has about 1.7 million rows and takes
about 290 MB with its two indexes; the rebuild takes about 1.5 minutes with the source tables cached and up to
about 40 minutes cold (it reads the whole of `featureloc` and `feature`).

## Logs

Logs are JSON lines on stdout, one object per event, from `tracing-subscriber`:

```json
{"timestamp": "2026-10-11T14:02:11.512Z", "level": "INFO",
 "fields": {"message": "flybase-mcp listening", "bind": "0.0.0.0:7200", "release": "FB2026_03"},
 "target": "flybase_mcp::server"}
```

`fields` holds the message and the event's structured fields. Database errors log `tool`, `sqlstate`, and
`error` with the server's message; the client receives a generic error without SQL text. Pool and permit
timeouts log at `WARN` with `tool`. Migrations log each `migration` name and its `elapsed_ms`. The
connection URL is never logged with its password.

`rmcp` logs one `ERROR` line, "failed to send pending response during drain", each time a client disconnects
before its response is written. It is not a server fault; do not alert on it.

### Runtime security refresh (October 2026)

The MCP and BLAST job Dockerfiles use Debian 13 (`trixie-slim`) runtimes and
apply available package upgrades during each build. The Rust builder, locked
application dependencies, BLAST+ 2.17.0 checksum, service UIDs, and health checks
remain unchanged. Build with `--pull`, scan the resulting images, and test the
actual runtime against the database and BLAST fixtures before replacing services.
No database migrations are needed for this runtime-only change.

Retain previous images for rollback. Before replacing BLAST, check its internal
health response for zero queued/running jobs; restarting loses in-memory job
metadata even though the state directory remains mounted. Keep the same state,
configuration, credentials, limits, and read-only database mounts. Validate MCP
initialization/tool discovery, a real read-only tool call, wiki access, and an
end-to-end BLAST search after deployment. Do not restart the main website.


### Cell-type and microRNA expression data

Run `python3 scripts/build_expression_bargraphs.py --help` for the release index builder. It reads the matching release’s `ExprBargraphData.bdbhash` through Perl DB_File. Supply a release-verified JSON manifest with `release`, `source_sha256` and `metadata_sha256`, plus the JSON plot definitions keyed by the five expression library paths. Each definition contains the website’s bins, metadata and sample pairings for that library. Mount the resulting standalone SQLite file read-only and set `FLYBASE_MCP_EXPRESSION_BARGRAPHS_PATH`. The server checks its schema, release and completion marker at startup.

Select `flycellatlas` on a gene report for mean expression and the percentage of cells expressing the gene in each cell type. The microRNA sections are `mirna_flyatlas2` (TPM) and `mirna_lai_development`, `mirna_lai_tissues`, and `mirna_lai_cell_lines` (RPMM). A measured zero is included. An absent profile yields an empty list when its release index is configured. Classic FlyAtlas microarray signal and the Knoblich neural-cell RPKM profile use the quantitative expression index.

## Website Batch Download columns

The optional `website_fields` mode of `batch_download` sends bounded HTTPS form requests to the public FlyBase Batch Download service at `https://flybase.org/cgi-bin/fbidbatch.pl`. Each request sends only the selected class, column names and that page's FlyBase IDs. It requires outbound HTTPS to flybase.org and a working system certificate store. It uses the release marker in the same export to verify it matches `FLYBASE_RELEASE`.

The public picker catalog is in `mcp/data/website_batch_fields.tsv`. When changing the FlyBase data release, refresh the class, field, label and group from that release's public Batch Download forms, verify them against File exports and update the catalog release in `website_fields.rs`. The mode reports its catalog release and availability through `list_options`.

### HitList website selectors

During a data-release update, compare `mcp/data/hitlist_conversions.tsv` and `mcp/data/hitlist_frequency_fields.tsv` with the website menus. Update the selector release in `mcp/src/tools/hitlist.rs` after checking the deployed forms and category members. Options expose `website_selector_release`. Stock conversion and frequency queries require the configured release to match those website menus and each returned page. Other conversions use the configured release-specific cross-reference catalogs.

### Gene representative publications

Build the optional gene representative-publications index from the matching
release's report archive with
`python3 scripts/build_representative_publications.py FBgn.zip FB2026_03 SHA256 papers.json`,
using the archive digest verified for that release. Mount the resulting file
read-only and set `FLYBASE_MCP_REPRESENTATIVE_PUBLICATIONS_PATH` to its container path.

### Binned RNA-seq similarity

For binned modENCODE similarity, supply a JSON manifest with `release` and a
`sha256` object keyed by the four release-relative `indices/arrays/expr_gensearch_*2.cat`
paths (stages, tissues, treatments, cells).
Run `python3 scripts/build_expression_bins.py RELEASE_ROOT MANIFEST RELEASE bins.json`
and configure the read-only projection via `FLYBASE_MCP_EXPRESSION_BINS_PATH`.

Include the release digest of `htdocs/js/rna-seq/rna-seq_profile_search.js` in
the expression bins manifest to also publish tissue, cell-line and treatment
groups. Developmental groups come from the stages catalog. All positions in
the MCP's expression bin options are one-based and refer to that dataset's
ordered `expression_bin_samples`. Profile bin conditions intersect across
datasets, including when one condition has no matches.

### BLAST database choices

Mount the worker's catalogue JSON read-only in the MCP container and set
`FLYBASE_MCP_BLAST_CATALOGUE_PATH` to that file. Use the same immutable
catalogue version on both services when replacing BLAST databases. The MCP
returns the supported species and programs for each database and checks
submitted pairs before queuing work. The BLAST database version is independent
of the FlyBase release used for reports.

The MCP reads the catalogue once at startup. Redeploy the MCP with the worker
when changing catalogue versions. A configured missing or invalid file prevents
startup. The JSON contains an optional `version` string and a `databases` array
with lowercase `species`, `category` and boolean `protein` on each entry.
Check the startup counts and `blast_submit(list_options=true)` after rollout.

### Published term memberships and exact annotations

Build the optional `entities_for_term` and `get_term` annotation index from the same FlyBase release as the server. The builder needs Python 3 with SQLite and Perl with DB_File.

```sh
python3 scripts/build_term_memberships.py --release FB2026_03 \
  --gobo-dir /path/to/flybase-server/indices/crossrefs/gobo \
  --output /path/to/term-memberships.sqlite
```

Mount the completed file read-only and set `FLYBASE_MCP_TERM_MEMBERSHIPS_PATH` to the container path. The index records the source hashes and release. A server without this optional index continues to serve Chado term annotations.

With `source=release_memberships`, the tool returns gene, gene group, or image IDs associated with a term. The published child graph includes relationships such as regulation that can bring different genes into a subtree. Set `include_descendants=false` for direct associations. Supply `additional_term_ids` to combine roots, for example a developmental stage and an anatomical term. Each result includes a matching term ID and a report link.

Regenerate an older index to enable `get_term`'s `annotation_view` options. Check an exact
field, a qualified statement, and a full page of report IDs after rollout. The release
ontology projection from `scripts/export_release_terms.pl` supplies OBO references in
the term report. Regenerate that projection to enable `external_references`.

## Publication DOI resolution

Exact DOI resolution uses the indexed `mcp.reference_doi` materialized view
from migration `010_reference_doi`. The normal MCP release migration refreshes
the view from Chado publication cross-references. It includes obsolete records
and grants the service's read-only role access to the view.

## Report phenotype indexes

Default `get_report` phenotype summaries and allele/aberration/balancer
phenotype pages use `mcp.feature_phenotype_genotype` and
`mcp.gene_phenotype_summary` from migration `011_phenotype_summary`. The normal
MCP release migration rebuilds both derived tables from `feature_genotype`,
`genotype`, `phenstatement`, `phenotype`, and `alleleof` relationships, skipping
stock-only genotypes that carry no phenotype statements, and grants read access
to `flybase_mcp`. When adding this migration in place on an already-serving
database (rather than a fresh release restore), apply `011_phenotype_summary.sql`
standalone in a transaction and record it in `mcp.migration_log` so earlier
destructive rebuild migrations (`002`–`008`) do not run against live traffic.

## Reference search and species assembly indexes

Migration `012_search_and_species_indexes` adds the `pub_miniref_trgm` GIN
trigram index on `public.pub (miniref)` (pairing with `pub_title_trgm` from
`003_cvterm_closure` so reference searches do not scan `pub`) and builds
`mcp.assembled_organism` (the small set of organisms with a non-obsolete
`golden_path` feature, read by `list_species`) with `SELECT` granted to
`flybase_mcp`. As with `011_phenotype_summary`, apply
`012_search_and_species_indexes.sql` standalone in a transaction and record it
in `mcp.migration_log` when upgrading an already-serving database in place.

## RNA-seq covering index

Migration `013_rnaseq_expression_covering` replaces `mcp.rnaseq_expression_ds_sample`
with the covering index `mcp.rnaseq_expression_ds_sample_cover (dataset, sample, value) INCLUDE (gene_id)`
so `rnaseq_profile_search` range scans can run as Index-Only Scans without random heap
fetches for `gene_id`. On fresh release restores, `flybase-mcp migrate` applies `013`
automatically; run `VACUUM ANALYZE mcp.rnaseq_expression` afterward (outside a transaction)
if you want immediate visibility-map coverage before autovacuum finishes. When upgrading an
already-serving database in place without blocking concurrent reads, run each step outside
a transaction: `CREATE INDEX CONCURRENTLY IF NOT EXISTS rnaseq_expression_ds_sample_cover ON mcp.rnaseq_expression (dataset, sample, value) INCLUDE (gene_id)`,
verify `indisvalid = true`, run `VACUUM ANALYZE mcp.rnaseq_expression`, then
`DROP INDEX CONCURRENTLY IF EXISTS mcp.rnaseq_expression_ds_sample`, and record
`013_rnaseq_expression_covering` in `mcp.migration_log`.

## Capability discovery

`find_capabilities` searches a release-matched catalog of FlyBase MCP tools and fixed selectors in-process
using BM25F plus local ONNX dense embeddings (`BAAI/bge-base-en-v1.5`) with zero external AI or search API
calls. (If `SENTRY_DSN` is configured and an unexpected ONNX inference failure occurs, only a fixed scrubbed
fault summary—never the caller's query text—is enqueued to the configured self-hosted error tracker.)
Build the sealed index directory offline directly from the exact local ONNX model and tokenizer using
`scripts/build_capability_index.py`:

```sh
python3 scripts/build_capability_index.py \
  --release "$FLYBASE_RELEASE" \
  --catalog /path/to/capability-catalog.json \
  --out /path/to/capability-index \
  --embed-onnx \
  --model BAAI/bge-base-en-v1.5 \
  --onnx-model /path/to/model_optimized.onnx \
  --tokenizer /path/to/tokenizer.json
```

Mount the completed directory read-only and set `FLYBASE_MCP_CAPABILITY_INDEX_DIR`. At startup the server
verifies the schema version, release match, SHA-256 digests of `catalog.json`, `vectors.f32`, the ONNX model,
and `tokenizer.json`, runs a startup ONNX embedding self-check, and verifies that every cataloged tool exists
in the server's registered tool list, every registered biological tool (all registered tools except
`find_capabilities` and `get_help`) has at least one capability card,
and no card recommends `find_capabilities` itself. A configured directory with missing, corrupted, or
mismatched files prevents startup. When unset, `find_capabilities` answers `backend_unavailable` and
`/health` reports `discovery: unconfigured`, while every other tool keeps working normally.
