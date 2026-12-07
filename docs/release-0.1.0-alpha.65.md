# Knit 0.1.0-alpha.65

One fix for the landing history of older runs.

A finished landing run stores the project as it was when the run was made. Runs
made before the merge order was checked against the project's repositories can
hold an order entry for a repository the project did not have yet. Such an entry
never had an effect: no step refers to that repository. `knit sync push`
validated the stored project with the rule for writing a new plan, kept those
runs local, and printed one long warning per run on every push.

**Changed:** a project that is the one a plan was made from (its fingerprint
matches the plan) is validated as a record: a merge-order entry for a repository
the project lacks is accepted. Everything else is checked as before, and a
project that changed after the plan was made is still validated strictly, so
writing and generating plans is unchanged. The affected runs now upload.

Runs that stay local for one reason share one line with their count and up to
three bundle names. The line no longer gives advice about adding repositories,
which cannot change a record of the past. A sync remote that runs an older Knit
and refuses such runs no longer blocks the rest of the push.
