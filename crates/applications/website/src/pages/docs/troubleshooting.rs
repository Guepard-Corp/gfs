use crate::components::CodeBlock;
use leptos::*;

#[component]
pub fn Troubleshooting() -> impl IntoView {
    view! {
        <div>
            <h1>"Troubleshooting"</h1>
            <p class="lead">"Common problems and how to solve them."</p>

            <h2>"Docker Is Not Running"</h2>
            <p>"Start Docker Desktop, or on Linux:"</p>
            <CodeBlock code="sudo systemctl start docker"/>

            <h2>"The Database Does Not Answer"</h2>
            <CodeBlock code={"gfs status\ngfs compute logs --tail 50"}/>
            <p>"If its container was deleted, bring the database back on its existing data:"</p>
            <CodeBlock code="gfs compute reprovision"/>

            <h2>"Port Already in Use"</h2>
            <p>"GFS picks a free port unless you pass "<code>"--port"</code>". "<code>"gfs status"</code>" shows the port in use, which can change when the database restarts. To keep a fixed port, choose it when you create the repository:"</p>
            <CodeBlock code="gfs init --database-provider postgres --database-version 17 --port 5433"/>

            <h2>"Too Many Clients Already"</h2>
            <p>"A commit needs a connection of its own. Connect your application with a regular role instead of "<code>"postgres"</code>", so that PostgreSQL keeps its reserved connections for GFS, or raise the limit when you create the repository:"</p>
            <CodeBlock code="gfs init --database-provider postgres --database-version 17 --param max_connections=200"/>

            <h2>"Checkout Refuses Because of Uncommitted Changes"</h2>
            <p>"The branch you check out has changes that were never committed. To discard them:"</p>
            <CodeBlock code="gfs checkout --force <BRANCH_NAME>"/>

            <h2>"Commits Use a Lot of Disk Space"</h2>
            <p>"On a filesystem without copy-on-write, such as ext4, every commit is a full copy of the database. "<code>"gfs status"</code>" says so. Put the repository on btrfs, XFS with reflink, or ZFS."</p>

            <h2>"Still Stuck?"</h2>
            <p><a href="https://github.com/Guepard-Corp/gfs/issues" target="_blank">"Open an issue on GitHub"</a>"."</p>
        </div>
    }
}
