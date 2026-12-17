# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.1] - 2026-12-17
### Details
#### Added
- Add native mode aggregate function by @mesejo in [#80](https://github.com/xorq-labs/xorq-datafusion/pull/80)
- Add map_concat scalar function by @mesejo in [#81](https://github.com/xorq-labs/xorq-datafusion/pull/81)
- Add json_get family of functions by @mesejo in [#82](https://github.com/xorq-labs/xorq-datafusion/pull/82)
- Address code review by @mesejo
- Address review round 1 by @mesejo

#### Changed
- Publish releases with PyPI trusted publishing by @mesejo in [#83](https://github.com/xorq-labs/xorq-datafusion/pull/83)

#### Fixed
- Pass every state column to merge by @mesejo in [#84](https://github.com/xorq-labs/xorq-datafusion/pull/84)
- Close the exit gate's remaining gaps by @mesejo
- Count a closer's own tickets for the whole close by @mesejo
- Keep the gate closed in a child forked mid-lock by @mesejo in [#85](https://github.com/xorq-labs/xorq-datafusion/pull/85)

## [0.4.0] - 2026-12-02
### Details
**Breaking:** xorq-datafusion now runs DataFusion 56. FFI table providers must be built against DataFusion 56 to register; `batchcorder_datafusion.TeeTableProvider` 55.x no longer registers, use `xorq_datafusion.TeeTableProvider` instead.

#### Changed
- Ignore roborev snapshots by @mesejo in [#62](https://github.com/xorq-labs/xorq-datafusion/pull/62)
- Load untracked secrets and user layers from .envrc by @mesejo in [#71](https://github.com/xorq-labs/xorq-datafusion/pull/71)
- DataFusion 56 and native TeeTableProvider by @mesejo in [#72](https://github.com/xorq-labs/xorq-datafusion/pull/72)

#### Fixed
- Keep pull threads out of Python at interpreter exit by @mesejo in [#60](https://github.com/xorq-labs/xorq-datafusion/pull/60)
- Return errors instead of panicking on bad Python callback values by @mesejo in [#64](https://github.com/xorq-labs/xorq-datafusion/pull/64)
- Python UDF/UDAF/UDWF over a shared StreamCache under contention by @mesejo in [#65](https://github.com/xorq-labs/xorq-datafusion/pull/65)
- Sum every partial state in the Summarize accumulators by @mesejo in [#66](https://github.com/xorq-labs/xorq-datafusion/pull/66)
- Fail the query when a UDWF flag method raises by @mesejo in [#67](https://github.com/xorq-labs/xorq-datafusion/pull/67)
- Give each window partition its own UDWF evaluator by @mesejo in [#68](https://github.com/xorq-labs/xorq-datafusion/pull/68)
- Gate Python callbacks at exit like the read-ahead pulls by @mesejo in [#69](https://github.com/xorq-labs/xorq-datafusion/pull/69)
- Keep UDWF evaluators alive instead of recording ids by @mesejo in [#74](https://github.com/xorq-labs/xorq-datafusion/pull/74)

## [0.3.0] - 2026-11-06
### Details
#### Added
- Add release.sh for steps 1-6 of the release flow by @mesejo in [#52](https://github.com/xorq-labs/xorq-datafusion/pull/52)

#### Changed
- Pin lint Python to 3.12 instead of 3.12.9 by @mesejo in [#50](https://github.com/xorq-labs/xorq-datafusion/pull/50)
- Project ibis batches in Rust and cache provider schemas by @mesejo in [#48](https://github.com/xorq-labs/xorq-datafusion/pull/48)
- Back PyRecordBatchProvider with DataFusion's StreamingTable by @mesejo in [#49](https://github.com/xorq-labs/xorq-datafusion/pull/49)
- Share one build cache between maturin and cargo, trim dev debuginfo by @mesejo in [#51](https://github.com/xorq-labs/xorq-datafusion/pull/51)
- Faster local builds and CI by @mesejo in [#54](https://github.com/xorq-labs/xorq-datafusion/pull/54)
- Upgrade DataFusion to 55 and load FFI table providers by @mesejo in [#53](https://github.com/xorq-labs/xorq-datafusion/pull/53)
- Drop 32-bit wheels, let every wheel build finish by @mesejo in [#58](https://github.com/xorq-labs/xorq-datafusion/pull/58)

## [0.2.11] - 2026-07-31
### Details
#### Fixed
- Drain re-entrant ibis reader on the blocking pool to avoid worker starvation by @mesejo in [#45](https://github.com/xorq-labs/xorq-datafusion/pull/45)

## [0.2.10] - 2026-07-02
### Details
#### Fixed
- Avoid nested runtime panic in wait_for_future by @mesejo in [#41](https://github.com/xorq-labs/xorq-datafusion/pull/41)
- Resolve ruff check violations across package and tests by @mesejo in [#42](https://github.com/xorq-labs/xorq-datafusion/pull/42)
- Unify execute_stream onto wait_for_future re-entry handoff by @dlovell in [#43](https://github.com/xorq-labs/xorq-datafusion/pull/43)

## [0.2.9] - 2026-06-09
### Details
#### Fixed
- SessionContext.sql re-entrancy panic (Already borrowed) by @mesejo in [#38](https://github.com/xorq-labs/xorq-datafusion/pull/38)
- Extend modified-method coverage to file/provider/metadata methods by @mesejo in [#39](https://github.com/xorq-labs/xorq-datafusion/pull/39)

## [0.2.8] - 2026-05-27
### Details
#### Added
- Add release profile optimizations to reduce binary size by @mesejo in [#34](https://github.com/xorq-labs/xorq-datafusion/pull/34)

#### Fixed
- Eliminate GIL/mutex deadlock in concurrent StreamCache scans by @mesejo in [#35](https://github.com/xorq-labs/xorq-datafusion/pull/35)

## [0.2.7] - 2026-05-14
### Details
#### Added
- Add tokio shutdown by @mesejo in [#32](https://github.com/xorq-labs/xorq-datafusion/pull/32)

#### Changed
- Upgrade DataFusion v51→v53, pyo3 0.26→0.28, arrow 57→58 by @mesejo in [#31](https://github.com/xorq-labs/xorq-datafusion/pull/31)

## [0.2.5] - 2025-12-17
### Details
#### Changed
- Update to v51 by @mesejo in [#28](https://github.com/xorq-labs/xorq-datafusion/pull/28)

## [0.2.4] - 2025-09-12
### Details
#### Changed
- Better error stacktraces by @mesejo in [#19](https://github.com/xorq-labs/xorq-datafusion/pull/19)
- Loosen pyarrow version by @mesejo in [#15](https://github.com/xorq-labs/xorq-datafusion/pull/15)

## [0.2.3] - 2025-06-30
### Details
#### Fixed
- Use vendored ibis for operations on PyTableProvider by @mesejo in [#17](https://github.com/xorq-labs/xorq-datafusion/pull/17)

## [0.2.2] - 2025-05-13
### Details
#### Added
- Support list of paths to read_csv or read_parquet by @mesejo in [#13](https://github.com/xorq-labs/xorq-datafusion/pull/13)

#### Changed
- Bump tokio from 1.44.1 to 1.44.2 by @dependabot[bot] in [#12](https://github.com/xorq-labs/xorq-datafusion/pull/12)

## New Contributors
* @dependabot[bot] made their first contribution in [#12](https://github.com/xorq-labs/xorq-datafusion/pull/12)
