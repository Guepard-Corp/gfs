use leptos::*;

#[component]
pub fn Configuration() -> impl IntoView {
    view! {
        <div>
            <h1>"Configuration"</h1>
            <p class="lead">"Files and environment variables that GFS reads."</p>

            <h2>"Files"</h2>
            <ul>
                <li><code>".gfs/config.toml"</code>" - Settings of one repository"</li>
                <li><code>"~/.gfs/config.toml"</code>" - Your identity and the telemetry setting, for every repository"</li>
            </ul>
            <p>"Change them with "<a href="/docs/commands/config">"gfs config"</a>"."</p>

            <h2>"Environment Variables"</h2>
            <ul>
                <li><code>"GFS_RUNTIME_PROVIDER"</code>" - Set to "<code>"kubernetes"</code>" to run databases on Kubernetes instead of Docker"</li>
                <li><code>"GFS_REPO_PATH"</code>" - Default repository of the MCP server"</li>
                <li><code>"GFS_MCP_TOKEN"</code>" - Token of the MCP server over HTTP"</li>
                <li><code>"GFS_SQLITE_DB_PATH"</code>" - SQLite database to use when the workspace holds several"</li>
                <li><code>"GFS_NO_TELEMETRY"</code>" - Set to "<code>"1"</code>" to disable telemetry"</li>
            </ul>
        </div>
    }
}
