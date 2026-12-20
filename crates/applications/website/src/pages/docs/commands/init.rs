use crate::components::CodeBlock;
use leptos::*;

#[component]
pub fn CommandInit() -> impl IntoView {
    view! {
        <div>
            <h1>"gfs init"</h1>
            <p class="lead">"Initialize a new GFS repository."</p>

            <h2>"Usage"</h2>
            <CodeBlock code="gfs init --database-provider <PROVIDER> --database-version <VERSION> [OPTIONS] [PATH]"/>

            <h2>"Options"</h2>
            <ul>
                <li><code>"--database-provider"</code>" (required) - Database type (e.g., "<code>"postgres"</code>", "<code>"mysql"</code>", "<code>"sqlite"</code>"). Run "<code>"gfs providers"</code>" to list them."</li>
                <li><code>"--database-version"</code>" (required) - Database version (e.g., "<code>"17"</code>" for PostgreSQL, "<code>"8.0"</code>" for MySQL)"</li>
                <li><code>"--port"</code>" (optional) - Host port to bind for the database container (e.g., "<code>"5432"</code>"). Defaults to Docker auto-assigning a free port."</li>
                <li><code>"--database-user"</code>", "<code>"--database-password"</code>", "<code>"--database-name"</code>" (optional) - Credentials and name of the database to create."</li>
                <li><code>"--size"</code>" (optional) - Size of the data volume on Kubernetes (e.g., "<code>"20Gi"</code>")."</li>
                <li><code>"--param NAME=VALUE"</code>" (optional, repeatable) - Engine setting in effect from the database's first boot (e.g., "<code>"max_connections=200"</code>"). Recorded in "<code>"[compute.params]"</code>" so later rebuilds re-apply it."</li>
            </ul>

            <h2>"Description"</h2>
            <p>"The "<code>"init"</code>" command creates a new GFS repository in the current directory. It:"</p>
            <ul>
                <li>"Creates a "<code>".gfs"</code>" directory to store repository metadata"</li>
                <li>"Starts a container with the specified database, or creates the database file for SQLite"</li>
                <li>"Returns once the database answers"</li>
            </ul>

            <h2>"Examples"</h2>
            <h3>"Initialize with PostgreSQL 17"</h3>
            <CodeBlock code="gfs init --database-provider postgres --database-version 17"/>

            <h3>"Initialize with MySQL 8.0"</h3>
            <CodeBlock code="gfs init --database-provider mysql --database-version 8.0"/>

            <h3>"Initialize with SQLite, without a container"</h3>
            <CodeBlock code="gfs init --database-provider sqlite --database-version 3"/>

            <h3>"Start from an existing DuckDB file"</h3>
            <p>"From version 0.9.0, "<code>"--from"</code>" starts the server on a copy of a DuckDB 1.x or 2.0 file. Close the file in every other program first. The original is left unchanged."</p>
            <CodeBlock code="gfs init --database-provider duckdb-server --database-version 2.0 --from mydb.duckdb"/>

            <h3>"Initialize with a connection ceiling of 200"</h3>
            <CodeBlock code="gfs init --database-provider postgres --database-version 17 --param max_connections=200"/>

            <h3>"Initialize on a fixed host port"</h3>
            <CodeBlock code="gfs init --database-provider postgres --database-version 17 --port 5432"/>

            <h2>"What Happens"</h2>
            <ol>
                <li>"A "<code>".gfs"</code>" directory is created in your current directory"</li>
                <li>"Docker pulls the specified database image if not already available"</li>
                <li>"A Docker container starts with the database"</li>
                <li>"Connection information is displayed"</li>
                <li>"The history is empty until your first "<code>"gfs commit"</code></li>
            </ol>

            <h2>"Query Your Database"</h2>
            <p>"Use "<code>"gfs query"</code>" to run SQL or open an interactive session. The client of the database, such as "<code>"psql"</code>", must be installed:"</p>
            <CodeBlock code="gfs query \"SELECT 1\"
    gfs query  # interactive terminal"/>

            <h2>"Requirements"</h2>
            <ul>
                <li>"Docker or Podman must be running, except for SQLite"</li>
                <li>"The directory must not already be a GFS repository"</li>
                <li>"Sufficient disk space for the database container"</li>
            </ul>

            <h2>"See Also"</h2>
            <ul>
                <li><a href="/docs/commands/providers">"gfs providers"</a>" - List available providers and versions"</li>
                <li><a href="/docs/commands/status">"gfs status"</a>" - Check repository status"</li>
            </ul>
        </div>
    }
}
