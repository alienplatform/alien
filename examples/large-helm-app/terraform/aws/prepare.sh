export PGUSER=acme_admin PGDATABASE=acme PGSSLMODE=verify-full PGSSLROOTCERT=/tmp/ca.pem
printf '%s\n' "$RDS_CA" > "$PGSSLROOTCERT"
psql -X -v ON_ERROR_STOP=1 <<'SQL'
CREATE EXTENSION IF NOT EXISTS vector;
SELECT 'CREATE ROLE acme LOGIN' WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'acme')
\gexec
GRANT USAGE, CREATE ON SCHEMA public TO acme;
SQL
# psql encrypts the password before sending the ALTER ROLE statement.
printf '%s\n' "$APP_PASSWORD" "$APP_PASSWORD" | psql -X -v ON_ERROR_STOP=1 -c '\password acme'
