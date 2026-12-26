# Practical Multi-Harness Evaluation Suite

Extended practical exams kept outside `evals/onboarding/` because they require
domain toolchains (such as `cairnc` + Z3) that minimal CI runners do not install.

## Running Model × Harness Comparisons

To compare the same model across multiple harnesses (for example `claude`,
`pi`, and `agy`), give each `(model, harness)` pair an isolated workspace
directory holding only the case's `spec.md`, let it write its answer, and
score every workspace with the exact same machine check:

```sh
spawn grade exam --suite evals/practical --workspaces /path/to/ws-model-harness
```

Record pass/fail and wall-clock duration alongside the preset's
`CleanPass` and `p80_exec_secs` metrics in `/api/grading` (`spawn grade diagnose --json`).

## Cases

- `l2-cairn-fence`: Cairn DSL v1 lease/fencing safety kernel verified by `cairnc verify` + Z3.
