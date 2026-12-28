#!/usr/bin/env bash
# Migrates and runs an application from examples/apps on a throwaway server,
# once for each side, and leaves the four files that the action takes.
#
# usage: scripts/example-app.sh APP mysql|mariadb|postgresql|sqlserver|sqlite|oracle
set -euo pipefail

app=examples/apps/$1
database=$2
# Drivers reach MariaDB as if it were MySQL, except for that of Java.
scheme=${database/mariadb/mysql}

# run HOST:PORT USER SIDE
if [ -f "$app/pom.xml" ]; then
  mvn -q -B -f "$app" compile
  run() {
    local url=jdbc:$database://$1/$3
    # The server signs its certificate itself.
    if [ "$database" = mariadb ]; then url+="?sslMode=trust"; fi
    if [ "$database" = oracle ]; then url=jdbc:oracle:thin:@//$1/FREEPDB1; fi
    mvn -q -B -f "$app" exec:java "-Dexec.args=$url $2 $3"
  }
elif [ -f "$app/requirements.txt" ]; then
  env=$(mktemp -d)
  python3 -m venv "$env"
  "$env/bin/pip" install -q -r "$app/requirements.txt"
  run() { (cd "$app" && "$env/bin/python" app.py "$scheme://$2@$1/$3" "$3"); }
elif [ -f "$app/go.mod" ]; then
  binary=$(mktemp)
  (cd "$app" && go build -o "$binary" .)
  run() { "$binary" "$scheme://$2@$1/$3" "$3"; }
elif [ -f "$app/Gemfile" ]; then
  (cd "$app" && bundle install --quiet)
  run() { (cd "$app" && bundle exec ruby app.rb "$scheme://$2@$1/$3" "$3"); }
elif [ -f "$app/composer.json" ]; then
  composer install --no-interaction --no-progress --working-dir "$app"
  run() { php "$app/app.php" "$scheme://$2@$1/$3" "$3"; }
elif ls "$app"/*.csproj > /dev/null 2>&1; then
  dotnet build "$app" -v quiet --nologo
  run() { dotnet run --no-build --project "$app" -- "$scheme://$2@$1/$3" "$3"; }
else
  npm ci --prefix "$app" --no-audit --no-fund
  run() { npm start --silent --prefix "$app" -- "$scheme://$2@$1/$3" "$3"; }
fi
# Docker Hub refuses a pull now and then.
start() {
  for wait in 10 30 0; do
    if docker run -d --rm --name db "$@"; then return; fi
    sleep "$wait"
  done
  return 1
}

wait_for() { for _ in $(seq 60); do "$@" > /dev/null 2>&1 && return; sleep 1; done; echo "server did not start" >&2; exit 1; }

case "$database" in
  mysql | mariadb)
    if [ "$database" = mysql ]; then
      image=mysql:8.4 client=mysql dump=mysqldump
    else
      image=mariadb:11.4 client=mariadb dump=mariadb-dump
    fi
    start -p 3306:3306 -e MYSQL_ALLOW_EMPTY_PASSWORD=1 -e MYSQL_ROOT_HOST=% "$image"
    wait_for docker exec db "$client" -h127.0.0.1 -e "select 1"
    for side in base branch; do
      docker exec db "$client" -e "create database $side; set global general_log_file = '/var/lib/mysql/$side.log'; set global general_log = on"
      run 127.0.0.1:3306 root "$side"
      docker exec db "$client" -e "set global general_log = off"
      docker exec db cat "/var/lib/mysql/$side.log" > "$side.log"
      docker exec db "$dump" --no-data "$side" > "$side.sql"
    done
    ;;
  postgresql)
    start -p 5432:5432 -e POSTGRES_HOST_AUTH_METHOD=trust postgres:17 \
      -c logging_collector=on -c log_destination=jsonlog -c log_directory=/tmp/log -c log_filename=all
    wait_for docker exec db psql -U postgres -h 127.0.0.1 -c "select 1"
    for side in base branch; do
      docker exec db psql -U postgres -q -c "create database $side" -c "alter database $side set log_statement = 'all'"
      run 127.0.0.1:5432 postgres "$side"
      # One log for all databases. Every entry names its own.
      docker exec db cat /tmp/log/all.json | grep "\"dbname\":\"$side\"" > "$side.log"
      docker exec db pg_dump -U postgres --schema-only "$side" > "$side.sql"
    done
    ;;
  sqlserver)
    export DB_PASSWORD=Weir_test_1
    start -p 1433:1433 -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD="$DB_PASSWORD" \
      mcr.microsoft.com/mssql/server:2022-latest
    query() { docker exec -i db /opt/mssql-tools18/bin/sqlcmd -b -I -C -S localhost -U sa -P "$DB_PASSWORD" "$@"; }
    wait_for query -Q "select 1"
    query -Q "create database base; create database branch"
    query -i /dev/stdin < scripts/mssql-log-start.sql
    for side in base branch; do run 127.0.0.1:1433 sa "$side"; done
    for side in base branch; do
      # Each file holds only what its own database received.
      query -d "$side" -y 0 -i /dev/stdin < scripts/mssql-log-read.sql > "$side.log"
      query -d "$side" -y 0 -i /dev/stdin < scripts/mssql-schema.sql > "$side.sql"
    done
    ;;
  sqlite)
    # Only the SQLAlchemy example runs on it. Its URL names a file.
    for side in base branch; do
      rm -f "$side.db" "$side.log"
      (cd "$app" && WEIR_LOG="$OLDPWD/$side.log" "$env/bin/python" app.py "sqlite:///$OLDPWD/$side.db" "$side")
      sqlite3 "$side.db" .schema > "$side.sql"
    done
    ;;
  oracle)
    export DB_PASSWORD=weir
    start -p 1521:1521 -e ORACLE_PASSWORD=weir gvenzl/oracle-free:slim
    # The first start unpacks the database.
    for _ in $(seq 180); do docker logs db 2>&1 | grep -q "DATABASE IS READY TO USE" && break; sleep 1; done
    docker cp scripts db:/tmp/weir
    plus() { docker exec db sqlplus -s "$1/weir@//localhost/FREEPDB1" "${@:2}"; }
    for side in base branch; do
      # What other databases call a database is a user here.
      docker exec -i db sqlplus -s system/weir@//localhost/FREEPDB1 <<SQL
        create user $side identified by weir quota unlimited on users;
        grant create session, create table, create view, create sequence to $side;
SQL
      plus system "@/tmp/weir/oracle-log-start.sql" "$side"
      run 127.0.0.1:1521 "$side" "$side"
      plus system "@/tmp/weir/oracle-log-read.sql" "$side" > "$side.log"
      plus "$side" "@/tmp/weir/oracle-schema.sql" > "$side.sql"
    done
    ;;
  *) echo "usage: $0 APP mysql|mariadb|postgresql|sqlserver|sqlite|oracle" >&2; exit 2 ;;
esac
