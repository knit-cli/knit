# Knit 0.1.0-alpha.59

`knit workspace status` and `knit auth status` list each project repository
once again in workspaces cloned with 0.1.0-alpha.48 through alpha.52. Those
clones could write a project file that names one repository id twice, a
contributor's fork and its upstream, and both commands printed that
repository twice. Knit now reads a project file that repeats an id with one
entry per id, keeping the first, which is the checkout the clone made. No
re-clone is needed.
