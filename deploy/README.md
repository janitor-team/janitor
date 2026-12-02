# Deployment

An Ansible playbook that deploys a Janitor instance onto one Debian 13
host. Every service runs as a rootless podman container under systemd,
next to PostgreSQL and Redis. Caddy serves them on the host's public
addresses.

## Before you start

- A Debian 13 host with an `ansible_user` that can use sudo without a
  password (or add `--ask-become-pass`), reachable over SSH with its
  host key in your `known_hosts`.
- A DNS name for it (`janitor_domain`), with ports 80 and 443 open so
  Caddy can get a certificate. For a test host without one, set
  `caddy_self_signed: true`.
- On the machine you run the playbook from: `ansible-core` and the
  collections in `ansible/requirements.yml`.
- The first run builds every image from the checkout.
  `use_prebuilt_images: true` pulls the published images instead.

## Deploying

In `deploy/ansible`:

1. Install the collections:

   ```
   ansible-galaxy collection install -r requirements.yml
   ```

2. Put your host into `inventory.ini`.

3. Write a vars file with at least `janitor_domain` and
   `janitor_github_org`. The defaults and their comments are in
   `group_vars/all.yml`.

4. Write a secrets file outside the repository, encrypted with
   ansible-vault if you like:

   ```
   janitor_db_password: "..."
   worker_password: "..."
   breezy_whoami: "Janitor Bot <bot@example.com>"
   ```

   The optional secrets (a GitHub token, the site login) are listed at
   the top of `group_vars/all.yml`.

5. Run the playbook (add `--ask-vault-pass` for an encrypted file):

   ```
   ansible-playbook site.yml -e @my-instance.yml -e @~/janitor-secrets.yml
   ```

With `breezy_github_token` set, each run prints the bot's SSH public key.
Add it to the bot's GitHub account before the first pull request is
opened.

The packages your campaigns need on the worker go in
`janitor_worker_extra_packages`, for example `[lintian-brush]` for the
lintian-fixes campaign, and your merge proposal templates in
`janitor_proposal_templates`.

## Checking it

As `ansible_user` on the host:

```
systemctl --user list-units 'janitor-*'
curl -s http://127.0.0.1:9911/health
```

The site is at `https://<janitor_domain>/`. To build a codebase, add it
and a candidate to the runner and schedule a run (lintian-fixes needs
`lintian-brush`, see above). The candidate's
`publish-policy` names one of `janitor_publish_policies`: `build-only`
only builds, and `propose` opens a pull request once the run is
approved (see [Review and publishing](../docs/runs.md#review-and-publishing)).

```
curl -s -X POST -H 'Content-Type: application/json' http://127.0.0.1:9911/codebases \
  -d '[{"name": "sysvbanner", "vcs_type": "git", "branch": "master",
        "url": "https://salsa.debian.org/debian/sysvbanner.git",
        "branch_url": "https://salsa.debian.org/debian/sysvbanner.git,branch=master"}]'
curl -s -X POST -H 'Content-Type: application/json' http://127.0.0.1:9911/candidates \
  -d '[{"codebase": "sysvbanner", "campaign": "lintian-fixes", "publish-policy": "build-only"}]'
curl -s -X POST -H 'Content-Type: application/json' http://127.0.0.1:9911/schedule \
  -d '{"codebase": "sysvbanner", "campaign": "lintian-fixes"}'
```

## Monitoring

`enable_monitoring: true` adds Prometheus, Grafana and Debian's metrics
exporters on the control host (the host in `[control]`), and the node
exporter on every host. It needs `grafana_admin_password` in your
secrets file. Grafana reads it only on its first start: to change it
later, change it in Grafana and set the var to match.

Prometheus (port 9090) and Grafana (port 3300) listen only on the
control host's loopback. Reach them over an SSH tunnel, then open
`http://localhost:3300/` and log in as `admin`:

```
ssh -L 3300:localhost:3300 -L 9090:localhost:9090 <ansible_user>@<control host>
```

Grafana opens on "Janitor: overview". The folder Janitor has a dashboard
for each service. Infrastructure has Hosts, "PostgreSQL and Redis" with
the node, PostgreSQL or Redis exporter, "Gitea and Garage" with Gitea or
Garage, and "Postfix" with the MTA and the Postfix or node exporter. The
third folder, From janitor.debian.net, has two dashboards fetched from
janitor.debian.net's repository. All are provisioned read-only. To
change one of the playbook's own, edit
`roles/monitoring/files/dashboards/<name>.yml` and run the playbook
again. The other two come from `grafana_dashboards_url`. The playbook
points the runner one at the runner's own request metrics,
`janitor_runner_http_requests_total` and
`janitor_runner_http_request_duration_seconds` by `method` and
`endpoint`, and gives it the uid `janitor-debian-net-runner`, since its
own uid, `janitor-runner`, is the uid of the playbook's runner
dashboard. Its "Error Rate by Endpoint (non-2xx)" panel becomes "Non-2xx
Rate by Endpoint", with the colours of the playbook's runner dashboard,
as most of those answers are a 503 to a worker asking for work while the
queue is empty, and its version tile drops the Rust version, which the
runner does not know. Its latency panels say that the runner measures
request times only up to 10 seconds, and its uptime tile is blue, not
red after 80 seconds, and shows the uptime now, so it is empty when the
runner is down.

On tiles and tables, green is fine, yellow often clears by itself, red
needs a fix, and blue is for information: a count, or a service at work.
Graphs use the same colours where a line stands for a result, a status
or errors. On the other graphs, the colours only tell the lines apart.

With worker hosts of their own (in `[worker]`), set `worker_name` for
each to its login in `janitor_workers`, in the inventory or its
host_vars, so the control host's run sees it: the worker health checks
carry it. The playbook stops when one is not in `janitor_workers`.

The service states (and their restarts, memory, CPU and start and stop
times, and the counts of crashed worker runs and failed mail filter runs
from the journal) come from a metrics file each host writes every 30
seconds (units.prom, the service states file), and the run counts and
the pipeline counts over time from one the control host writes every
minute (runs.prom, the run counts file), both read by the node exporter.
Tiles and bars that show the current number of items in a pipeline stage
read it from PostgreSQL directly. On them, only the change over the last
hour, the queue items held by ended runs and, when the runner does not
report them, the runs in progress come from that file. An old, missing
or unreadable file, or a node exporter that does not answer, makes the
panels that use them wrong or empty: "Service state data age, per host
and file" and "Node exporter answers, per host" on Hosts show which, and
ServiceStatesMissingOrOld fires. Without the node exporter there are no
service states and no change over the last hour, so the tiles show only
what the services' own metrics and health checks give, and the queue
items held by ended runs cannot be counted, so they count as waiting.

Prometheus scrapes what the playbook runs. To have it scrape other
services too, add their entries to `prometheus_extra_scrape_configs`
in Prometheus's own scrape config format, each with its own `job_name`.

## Upgrading

Run the playbook again. It checks out the newest commit of
`janitor_branch`, builds its images (or pulls them) and restarts each
service whose image changed.

The playbook loads the schema only into an empty database.

## Backing up

Running the playbook again makes everything else from your vars. Back
up the database and these directories on the host:

```
sudo -u postgres pg_dump -Fc janitor > janitor.dump
tar -C ~ -czf janitor-files.tar.gz janitor/data janitor/gnupg-archive .config/janitor-ssh
```

`janitor/gnupg-archive` holds the key the apt repository is signed with,
and `.config/janitor-ssh` the bot's SSH key.

## Trying it in a VM

`vagrant up` in `deploy/` makes one VM with the libvirt provider and
runs the playbook in it with the fake secrets of
`ansible/group_vars/vagrant.yml`. The site is then at
`https://192.168.56.10/`, with a self-signed certificate. The
`JANITOR_*` variables at the top of the Vagrantfile pick the checkout or
branch to deploy, pre-built images, and the VM's size and address.
