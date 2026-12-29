#!/usr/bin/env bash
# Runs the comparison for action.yml and publishes the report.
set -euo pipefail

work=$(mktemp -d)
# Statements from another source, such as `weir mybatis`, come as SQL already.
queries() {
  case "$1" in
    *.sql) cat "$1" ;;
    *) "$WEIR" collect --database "$DATABASE" "$1" ;;
  esac
}
queries "$BEFORE_LOG" > "$work/before-queries.sql"
queries "$AFTER_LOG" > "$work/after-queries.sql"
for side in before after; do
  # Nothing to compare would look like nothing got worse.
  if ! [ -s "$work/$side-queries.sql" ]; then
    echo "::error::no queries in the $side log, check that the server logs every statement"
    exit 2
  fi
done
args=(--database "$DATABASE" --before "$BEFORE_SCHEMA" --after "$AFTER_SCHEMA"
  --before-queries "$work/before-queries.sql" --after-queries "$work/after-queries.sql")
if [ "$STRICT" = true ]; then args+=(--strict); fi
if [ -n "${CONFIG:-}" ]; then args+=(--config "$CONFIG"); fi

code=0
"$WEIR" diff "${args[@]}" > "$work/text" || code=$?
if [ "$code" -gt 1 ]; then exit "$code"; fi

# The logs hold the migrations, too. Those of both sides have run already.
case "$DATABASE $BEFORE_LOG $AFTER_LOG" in
  *.sql | *".sql "*) ;;
  mysql* | mariadb* | postgresql* | oracle* | sqlserver*)
    "$WEIR" collect --database "$DATABASE" --migrations "$BEFORE_LOG" > "$work/before-migrations.sql"
    "$WEIR" collect --database "$DATABASE" --migrations "$AFTER_LOG" > "$work/migrations.sql"
    new=(--database "$DATABASE" --schema "$BEFORE_SCHEMA" --known "$work/before-migrations.sql")
    if [ "$STRICT" = true ]; then new+=(--strict); fi
    if [ -n "${CONFIG:-}" ]; then new+=(--config "$CONFIG"); fi
    blocked=0
    "$WEIR" migration "${new[@]}" "$work/migrations.sql" > "$work/locks" || blocked=$?
    if [ "$blocked" -gt 1 ]; then exit "$blocked"; fi
    if [ "$blocked" -gt "$code" ]; then code=$blocked; fi
    if [ "$(wc -l < "$work/locks")" -gt 1 ]; then
      { echo; echo "new migrations"; echo; sed "s|$work/||g" "$work/locks"; } >> "$work/text"
    fi
    ;;
esac
# The files in the repository have lines that GitHub can mark. Those of the base commit
# have run already. This only adds to the report, so a mistake here is no reason to fail.
if [ -n "${MIGRATIONS:-}" ] && [ -n "${BASE:-}" ]; then
  marked=(--database "$DATABASE" --github --schema "$BEFORE_SCHEMA")
  if [ -n "${CONFIG:-}" ]; then marked+=(--config "$CONFIG"); fi
  if { git cat-file -e "$BASE^{commit}" 2> /dev/null || git fetch --quiet --depth 1 origin "$BASE"; } &&
    mkdir "$work/base" && git archive "$BASE" | tar -x -C "$work/base"; then
    # There can be no migrations before the first one.
    if [ -e "$work/base/$MIGRATIONS" ]; then marked+=(--known "$work/base/$MIGRATIONS"); fi
    "$WEIR" migration "${marked[@]}" "$MIGRATIONS" ||
      echo "::warning::could not read $MIGRATIONS, so no lines are marked"
  else
    echo "::warning::could not get the base commit, so no lines are marked"
  fi
fi
"$WEIR" diff "${args[@]}" --mermaid > "$work/diagram" 2> /dev/null || true

marker="<!-- weir -->"
{
  echo "$marker"
  if [ "$code" -eq 0 ]; then echo "### Weir: no query got worse"; else echo "### Weir: problems found"; fi
  echo
  # Four backticks, because SQL can contain three. Comments hold 65536 characters.
  echo '````'
  sed "s|$work/||g" "$work/text" | head -c 40000
  echo
  echo '````'
  if [ -s "$work/diagram" ] && [ "$(wc -c < "$work/diagram")" -lt 20000 ]; then
    echo '```mermaid'
    cat "$work/diagram"
    echo '```'
  fi
} > "$work/report.md"
cat "$work/text"
if [ -n "${RUNNER_TEMP:-}" ]; then cp "$work/text" "$RUNNER_TEMP/weir-report.txt"; fi
cat "$work/report.md" >> "$GITHUB_STEP_SUMMARY"

if [ "$COMMENT" = true ] && [ -n "$PR" ]; then
  comments="repos/$GITHUB_REPOSITORY/issues/$PR/comments"
  # Pull requests from forks get a read-only token. The summary still has the report.
  id=$(gh api --paginate "$comments" --jq ".[] | select(.body | startswith(\"$marker\")) | .id" | head -n 1) || id=
  if [ -n "$id" ]; then
    gh api -X PATCH "repos/$GITHUB_REPOSITORY/issues/comments/$id" -F body=@"$work/report.md" > /dev/null || echo "::warning::could not update the comment"
  else
    gh api "$comments" -F body=@"$work/report.md" > /dev/null || echo "::warning::could not post the comment"
  fi
fi
exit "$code"
