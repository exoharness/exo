# Task split

Both files list τ-bench `banking_knowledge` task ids from τ v1.0.1
(`data/tau2/domains/banking_knowledge/tasks.json`, SHA-256
`213c7f3e6dc0420b1184ee271e39e38c6ece3c43edfa362db49a560828ebd543`). `setup.sh` checks this hash.

| File            | Tasks | Use                                                                                            |
| --------------- | ----- | ---------------------------------------------------------------------------------------------- |
| `train61.txt`   | 61    | learning phase: tasks run in a seed-fixed order, with τ's grades shown to the agent after each |
| `heldout36.txt` | 36    | test phase: no grades shown; every number in the README is on these tasks                      |

The two lists share no task, and together they are all 97 tasks of the domain. The 36 held-out tasks were fixed
before any EXO run: they were the test split of an earlier study on this domain. The 61 training tasks are
the other 61.

The held-out set was chosen with run history that is not public (past success rates, used to spread difficulty), so
the lists are given as data rather than regenerated. `report_exo.py` recomputes everything it reports about the split
(case type and closeness to training) from τ's public task file.
