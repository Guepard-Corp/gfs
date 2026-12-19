use crate::components::CodeBlock;
use leptos::*;

#[component]
pub fn CommandProviders() -> impl IntoView {
    view! {
        <div>
            <h1>"gfs providers"</h1>
            <p class="lead">"List available database providers and their supported versions."</p>

            <h2>"Usage"</h2>
            <CodeBlock code="gfs providers [PROVIDER]"/>

            <h2>"Description"</h2>
            <p>"The "<code>"providers"</code>" command displays all supported database providers along with their available versions and features."</p>

            <h2>"Examples"</h2>
            <h3>"List all providers"</h3>
            <CodeBlock code="gfs providers"/>
            <p>"Output:"</p>
            <pre><code>"  database_provider | version            | features\n  ------------------+--------------------+-------------------------------\n  clickhouse        | 24.8.14.39         | schema, import\n  duckdb-server     | 2.0                | schema\n  elasticsearch     | 8.15.3             | schema, import, export\n  mongodb           | 7.0                | schema, import, export\n  mysql             | 8.0, 8.1           | tls, schema, masking, backup,…\n  postgres          | 14, 15, 16, 17, 18 | tls, schema, masking, auto-sc…\n  sqlite            | 3                  | schema, export, import"</code></pre>

            <h3>"Show details for a specific provider"</h3>
            <CodeBlock code="gfs providers postgres"/>

            <h2>"Supported Providers"</h2>
            <h3>"PostgreSQL"</h3>
            <ul>
                <li><strong>"Versions:"</strong>" 14, 15, 16, 17, 18"</li>
                <li><strong>"Features:"</strong>" TLS, schema management, data masking, auto-scaling, performance monitoring"</li>
            </ul>

            <h3>"MySQL"</h3>
            <ul>
                <li><strong>"Versions:"</strong>" 8.0, 8.1"</li>
                <li><strong>"Features:"</strong>" TLS, schema management, data masking, backup, import"</li>
            </ul>

            <h3>"ClickHouse"</h3>
            <ul>
                <li><strong>"Versions:"</strong>" 24.8.14.39"</li>
                <li><strong>"Features:"</strong>" Schema extraction, schema-aware history, and SQL/CSV import"</li>
            </ul>

            <h3>"MongoDB"</h3>
            <ul>
                <li><strong>"Versions:"</strong>" 7.0"</li>
                <li><strong>"Features:"</strong>" Schema extraction (collections and sampled field paths), schema-aware history, mongodump archive import and export, mongosh queries"</li>
            </ul>

            <h3>"Elasticsearch"</h3>
            <ul>
                <li><strong>"Versions:"</strong>" 8.15.3"</li>
                <li><strong>"Features:"</strong>" Schema extraction (indices and mapped field paths), schema-aware history, bulk file import and export with mappings, HTTP queries such as GET /_cat/indices"</li>
            </ul>

            <h3>"SQLite"</h3>
            <ul>
                <li><strong>"Versions:"</strong>" 3"</li>
                <li><strong>"Features:"</strong>" Schema extraction, SQL import and export. The database is a file: no container and no server, so "<code>"gfs compute"</code>" and "<code>"gfs user"</code>" do not apply"</li>
            </ul>

            <h3>"DuckDB"</h3>
            <ul>
                <li><strong>"Provider name:"</strong>" "<code>"duckdb-server"</code></li>
                <li><strong>"Versions:"</strong>" 2.0"</li>
                <li><strong>"Features:"</strong>" Schema extraction, and DuckDB 2.0 served over its Quack protocol from a container"</li>
            </ul>

            <h2>"Use Case"</h2>
            <p>"Run this command before initializing a repository to see what database providers and versions are available."</p>

            <h2>"See Also"</h2>
            <ul>
                <li><a href="/docs/commands/init">"gfs init"</a>" - Initialize a repository with a specific provider"</li>
            </ul>
        </div>
    }
}
