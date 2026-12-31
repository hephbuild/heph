# Approval: a target that asks a person before it runs.
#
# A target declares `approval` in one of two forms:
#   - `approval = True`                                  only asks
#   - `approval = {"required": True, "notice": [name]}`  asks, and shows those deps
#
# A notice uses the name that the target gives the dep: `plan` for
# `deps = {"plan": ...}`, or `deps` for the unnamed deps of `deps = [...]`. A
# notice on a group shows all of its members. heph refuses a notice that names no
# dep, and the error lists the names that would work.
#
# Deps have names on the drivers built into heph, such as `exec` and `bash`. Most
# deps of a plugin's driver have none: a notice cannot show the `image` of an
# `oci.push`.
#
# An entrypoint (`entrypoint = True`) with `approval` asks before each run, once
# its deps are built. See `psql_prod` below.
#
# The interactive TUI shows the prompt in its live view. Press `y` to approve, `n`
# to reject, or Enter to read the notice. Without the TUI, heph logs the notice and
# never prompts. The target then runs only with `--auto-approve`:
#
#   heph run //approval:deploy_db --auto-approve
#   heph run //approval:wipe_staging --auto-approve
#
# Both of these targets set `cache = False`, so heph asks on every run. A deploy
# must run even when its inputs are unchanged.

# Writes the migration plan that the deploy shows as its notice. In a real setup,
# this is the output of `terraform plan` or `atlas migrate diff`, a rendered
# Kubernetes diff, or anything else that a person must read before they approve.
plan = target(
    name = "migration_plan",
    driver = "bash",
    out = "plan.txt",
    run = """
cat > $OUT <<'PLAN'
=== Database migration plan: orders-service @ prod ===

  ALTER TABLE orders ADD COLUMN fulfilled_at timestamptz;
  CREATE INDEX CONCURRENTLY idx_orders_fulfilled_at ON orders (fulfilled_at);
  UPDATE orders SET fulfilled_at = shipped_at WHERE status = 'shipped';
  DROP COLUMN orders.legacy_shipped_flag;          -- IRREVERSIBLE

Estimated rows rewritten : 4,812,003
Estimated lock time      : ~0s (CONCURRENTLY)
Estimated duration       : 6-9 min
Rollback                 : restore from snapshot prod-2026-06-28-0300

Review the statements above before approving. This runs against PRODUCTION.
PLAN
""",
)

# A deploy with a long notice: the prompt shows the migration plan. `run` gets the
# path of the dep `plan` (the file plan.txt) in `$SRC_PLAN`.
target(
    name = "deploy_db",
    driver = "bash",
    labels = ["deploy"],
    approval = {"required": True, "notice": ["plan"]},
    deps = {"plan": plan},
    cache = False,
    run = "echo 'applying migration to prod...'; cat $SRC_PLAN; echo 'done.'",
)

# An entrypoint that asks before each run, then gives your terminal to the command.
target(
    name = "psql_prod",
    driver = "bash",
    entrypoint = True,
    approval = True,
    run = "echo 'connected to prod.'",
)

# A destructive action without a notice. heph only asks for a confirmation.
target(
    name = "wipe_staging",
    driver = "bash",
    labels = ["deploy"],
    approval = True,
    cache = False,
    run = "echo 'wiping staging environment...'; echo 'staging reset complete.'",
)
