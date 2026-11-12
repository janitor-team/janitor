# Running Janitor in production

There are [containers](containers.md) available for each of the Janitor services.

[pre-built containers](https://github.com/jelmer/janitor/packages) are
available, but you can also create them yourself:

```console
$ sudo apt install \
    buildah \
    make
$ make build-all
```

## PostgreSQL

The services share a single PostgreSQL database. Before starting anything,
load the schema:

```console
$ createdb janitor
$ cat schema/state.sql | psql janitor
$ cat schema/debian/debian.sql | psql janitor  # only if using the Debian-specific features
```

Point `database_location` in `janitor.conf` at it. A password is better kept
in `PGPASSWORD` or `~/.pgpass` than in the URL.

Workers log in to the runner with HTTP Basic Auth. See
[Registering workers](#registering-workers).

Registering a worker only tells the runner which login to accept. The worker
needs the same name and password. `janitor-worker` looks for them in this order:
`--credentials <file>` (a JSON file with `login`/`password`), then the
`WORKER_NAME`/`WORKER_PASSWORD` environment variables. Passwords embedded in
`--base-url` are rejected, since the URL ends up in logs.

## Redis

Janitor needs a running Redis server. Set `redis_location` in
`janitor.conf`:

```
redis_location: "redis://localhost"
```

## Logs and artifacts

In `janitor.conf`, set where Janitor keeps the logs of each run and the files
the runs build, such as Debian packages:

```
logs_location: "/srv/janitor/logs"
artifact_location: "/srv/janitor/artifacts"
```

Each can be:

- a local directory (with containers, mount it at the same path in each one);
- a Google Cloud Storage bucket, `gs://<bucket>`;
- an S3 bucket, `s3://<bucket>` or `s3://<bucket>/<prefix>`. The services
  take the endpoint, region and credentials from the `AWS_ENDPOINT_URL`,
  `AWS_REGION`, `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` environment
  variables.

To move the logs to a new location, change `logs_location` and restart the
services. Then run:

```console
$ janitor-migrate-logs --config janitor.conf <old location> <new location>
```

Older logs don't show up on the site until `janitor-migrate-logs` has
moved them, since the services read from the new location straight away.

## Forge credentials

Publishing merge proposals requires a forge API token (GitHub/GitLab/etc),
which publish and runner read from breezy's own credential store. Log in to
each forge the janitor publishes to:

```console
$ brz github-login
$ brz gitlab-login https://salsa.debian.org/
$ brz gitea-login https://gitea.example.com/
$ brz launchpad-login janitor-bot
```

## Reverse proxy

Several services share one host name behind a reverse proxy, each listening
on its own `--public-port`:

- `/cupboard/`: `janitor-cupboard` (8091 by default)
- `/git/`: `janitor-git-store` (9924 by default), if using Git
- `/bzr/`: `janitor-bzr-store` (9930 by default), if using Bazaar
- `/dists/`: `janitor-archive` (9915 by default), if serving the Debian apt
  archive
- `/runner/`: `janitor-runner` (9919 by default), if workers connect through
  the proxy
- `/`: `janitor-site` (8090 by default), for everything else

With nginx:

```
location /cupboard/ {
    proxy_pass http://localhost:8091;
    proxy_set_header Host $http_host;
}

location /git/ {
    proxy_pass http://localhost:9924;
    proxy_set_header Host $http_host;
}

location /bzr/ {
    proxy_pass http://localhost:9930;
    proxy_set_header Host $http_host;
}

location /dists/ {
    proxy_pass http://localhost:9915;
    proxy_set_header Host $http_host;
}

location /runner/ {
    proxy_pass http://localhost:9919;
    proxy_set_header Host $http_host;
}

location / {
    proxy_pass http://localhost:8090;
    proxy_set_header Host $http_host;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
}
```

Drop the `/git/`, `/bzr/`, `/dists/` or `/runner/` blocks for any of those
services you don't need. If the git store is not at `/git/` under the external
URL, pass its public URL to `janitor-site` and `janitor-cupboard` with
`--git-url`.

Pass the same `--external-url` to `janitor-site` and `janitor-cupboard`: the
cupboard relies on the site for logging in, live updates, raw diffs and
rescheduling runs.

If there is no publisher, pass an empty `--publisher-url` to `janitor-cupboard`
to leave out the pages about publishing.

If the git store has a host name of its own, run it with `--path-prefix=/` and
pass its URL to both as `--git-url`. If the codebases use another URL for it,
e.g. one on an internal network, pass that as `--internal-git-url` and the
public one is shown instead. The bzr store takes `--path-prefix` too.

### Serving the site under a path

The site and the cupboard serve their pages under the path of
`--external-url`. With `--external-url https://example.com/janitor/`,
the pages, the API, the static files and the login are all under
`/janitor/`, and the cupboard is under `/janitor/cupboard/`, so the
reverse proxy must pass that path on unchanged. The links in the pages
and the login cookies use the path too, and the OAuth callback is
`https://example.com/janitor/oauth/callback`.

The apt lines and the clone URLs the site shows are under the path as
well, so the proxy also needs to send `/janitor/dists/` to
`janitor-archive` as `/dists/`. With `--path-prefix /janitor/git`,
`janitor-git-store` serves `/janitor/git/` itself, and with
`--path-prefix /janitor/bzr`, `janitor-bzr-store` serves `/janitor/bzr/`
itself, so the proxy passes those paths on unchanged. With `--git-url`,
the git clone URLs use that URL instead. The admin ports (`/health` and
`/metrics`) are not under the path.

## Web UI login

The web UI supports OAuth2 login, configured via `oauth2_provider` in
`janitor.conf`:

```
oauth2_provider {
  base_url: "https://salsa.debian.org/"
  qa_reviewer_group: "janitor-reviewers"
  publisher_group: "janitor-publishers"
  admin_group: "janitor-admins"
}
```

Any account at the provider can log in. `qa_reviewer_group`,
`publisher_group` and `admin_group` can be used to restrict some
permissions to a select group at the provider.

- Every logged-in user can reschedule runs and post reviews of them.
- Only reviews by members of `qa_reviewer_group` approve or reject a run
  for publishing.
- Only members of `publisher_group` can ask for a codebase to be
  published.
- Members of `admin_group` can also manage workers, runs, merge proposals
  and publishing.

`client_id`/`client_secret` can go directly in `oauth2_provider`, or be left
out and set via the `OAUTH2_CLIENT_ID`/`OAUTH2_CLIENT_SECRET` environment
variables instead, which are used as a fallback if the config fields are empty.

The provider needs a matching OAuth App/client registered with it first,
with its callback URL set to `<external_url>/oauth/callback`.

### API tokens

Scripts use an API token instead. Once logged in, open "API tokens" on
the cupboard page and create one there, then send it as an
`Authorization: Bearer <token>` header to the API. `janitor-admin`
sends the token set in `JANITOR_TOKEN`. Tokens have a limited lifetime.
The same page lists and deletes them.

The API is documented at `<external_url>/api/docs`, and the cupboard API
at `<external_url>/cupboard/api/docs`.

## Optional configuration

A few `janitor.conf` fields are optional, each with a clean fallback if left
unset:

- `git_location`/`bzr_location` - where `git_store`/`bzr_store` repos live
  (a local path, or a remote URL pointing at a `git_store`/`bzr_store`
  instance). Without these, that VCS type is not available at all.
- `otlp_endpoint` - an OTLP collector endpoint (HTTP/protobuf); if set,
  enables distributed tracing at a 0.1 sample rate. The stock
  `openzipkin/zipkin` image does not accept OTLP. No tracing without it.
- `user_agent` - the HTTP User-Agent sent on outbound requests. Falls back to
  `janitor/<version>` if unset.
- `hide_reviewer_identities` - if `true`, visitors who are not logged in
  see a login link instead of each reviewer's e-mail address. If unset,
  everyone sees the addresses.

For a Janitor instance, you probably want a custom website in combination with
the Janitor API. See the existing instances for inspiration.

## Forge webhooks

A webhook lets a forge tell the Janitor about each push. Use
`<external_url>/webhook` as the webhook URL, called `$WEBHOOK_URL` below.

After a push to the branch at a codebase's URL, the Janitor updates its merge
proposals for that codebase if necessary.

GitHub: in the repository's Settings, open Webhooks and choose Add webhook.
Set the Payload URL to `$WEBHOOK_URL` and pick "Just the push event".

GitLab: in the project's Settings, open Webhooks and choose Add new webhook.
Set the URL to `$WEBHOOK_URL` and tick "Push events".

Gitea: in the repository's Settings, open Webhooks, choose Add Webhook and
then Gitea. Set the Target URL to `$WEBHOOK_URL` and pick "Push Events" under
Trigger On.

`janitor.site.webhook` adds the webhook to every codebase's repository on
GitHub or GitLab at once:

```console
$ python3 -m janitor.site.webhook --runner-url http://localhost:9911 $WEBHOOK_URL
```

## Worker images

The published worker image carries Debian's build tooling, but it carries no
codemods. Build your own worker image based on the published one with the
codemods your campaigns need installed.

See [Custom worker tooling](containers.md#custom-worker-tooling) for the
Dockerfile to start from, then run your image in place of the published one.

## sbuild chroots

Workers build Debian packages with `sbuild` in unshare mode. For each build,
`sbuild` unpacks a tarball from `~/.cache/sbuild` named after the campaign's
`build_distribution`, such as `lintian-fixes-amd64-sbuild.tar.xz`.

`create-sbuild-chroot-unshare.py` creates the tarball for a distribution
defined in `janitor.conf` with `mmdebstrap`, and links it under the
`build_distribution` of each campaign based on that distribution. Run it on
the host, from a checkout set up as in [CONTRIBUTING.md](../CONTRIBUTING.md):

```console
$ sudo apt install mmdebstrap dpkg-dev
$ ./create-sbuild-chroot-unshare.py --config janitor.conf unstable
```

Without a distribution name it does every distribution in `janitor.conf`. The
worker container looks in `/root/.cache/sbuild`, so mount the directory there
with `--volume ~/.cache/sbuild:/root/.cache/sbuild`.

Run the script again after adding a campaign, and at least once a week:
`sbuild` stops using a tarball older than `$unshare_mmdebstrap_max_age` (one
week by default).

## Registering workers

Workers log in to the runner with a name and password stored in the `worker`
table. Register one with `janitor-admin`, which makes up the password for you:

```console
$ export JANITOR_TOKEN=<token>
$ janitor-admin --url https://your-janitor-instance/ worker add myworker
Created worker myworker
Password: <generated password>
(Store this password now; it is not recoverable.)
```

This calls the admin-only `POST /cupboard/api/workers` API on the cupboard, which
generates a random password, stores its hash, and returns the plaintext password once
in the response. It isn't kept anywhere in recoverable form, so copy it down when it's
printed.

## Adding a new campaign

### Define the campaign

Each campaign has a `campaign` block in `janitor.conf`, like the
`lintian-fixes` one in the [quickstart](quickstart.md#define-a-campaign).
`name` is what candidates refer to, and `branch_name` is the name of the
branch that merge proposals come from.

`command` is the codemod script, which makes the change.

With `debian_build`, the worker builds the changed code as a Debian
package. `base_distribution` is the Debian release to build on, such as
`unstable`, and names a `distribution` block in `janitor.conf`. That
block says where the release comes from and how to build on it. The build
gets its build dependencies mainly from that release.

`build_distribution` is the distribution name that the campaign's
packages are built for, with `build_suffix` added to their version. It
is only a name for this campaign's builds and needs no `distribution`
block of its own.

The worker builds in an sbuild chroot, a tarball of a minimal Debian
system made from the `base_distribution` release. After adding the
campaign, update the chroots as [sbuild chroots](#sbuild-chroots) shows.

For code that is not a Debian package, use `generic_build {}` in place of
`debian_build`. The worker then finds the code's build system, such as a
`Makefile`, builds the code and runs its tests.

The services read `janitor.conf` when they start, so restart them after
adding a campaign.

### Write the codemod script

Every campaign has a codemod script that makes the change. It runs in the
directory that holds the code and can change whatever it needs to. See
[this blog post](https://www.jelmer.uk/silver-platter-intro.html) for more
information about creating codemod scripts. The script follows
silver-platter's
[codemod protocol](https://github.com/jelmer/silver-platter/blob/master/codemod-protocol.md),
and the
[example recipes](https://github.com/jelmer/silver-platter/tree/master/examples/recipes)
show some real codemods.

You can test the script on its own with silver-platter. In a checkout of a
Debian package, run:

```console
$ debian-svp apply --diff /path/to/myscript
```

This commits the change to that checkout.

### Write the merge proposal text

The description of a merge proposal comes from a template named after the
campaign: `lintian-fixes.md` for forges that take Markdown,
`lintian-fixes.txt` for the others. Put the templates in a directory the
publisher can read, and pass it to `janitor-publish` with
`--template-env-path`.

Templates use the [MiniJinja syntax](https://docs.rs/minijinja/latest/minijinja/syntax/index.html).
A description template can use:

- `campaign`: the campaign name.
- `codebase`: the codebase name.
- `log_id`: the run id.
- `role`: the branch role, such as `main`.
- `codemod`: the `context` that the codemod script writes to `$SVP_RESULT`.
  Each of its keys is also a variable of its own, such as `applied` for
  lintian-brush.
- `debdiff`: for Debian campaigns, the debdiff between the package built by
  the run and the one built without the change, when there is one.
- `external_url`: the URL given to `janitor-publish` with `--external-url`,
  without a trailing slash.

It can also call these functions:

- `debdiff_is_empty(debdiff)`: whether the debdiff shows no changes.
- `markdownify_debdiff(debdiff)`: the debdiff as Markdown.
- `parseaddr("Name <email>")`: splits an address into `[name, email]`.

For example, a `lintian-fixes.md`:

```
Fix some issues reported by lintian

{% for fix in applied %}
* {{ fix.summary }}
{% endfor %}
```

The proposal's title and the commit message it suggests for the merge can
come from `title` and `commit_message` in a `merge_proposal` block of the
campaign. They are templates too:

```
campaign {
  name: "lintian-fixes"
  ...
  merge_proposal {
    title: "Fix {{ applied|length }} lintian issues"
  }
}
```

They can use the keys of the codemod script's `context`, `external_url`
and the functions above. Where the forge supports labels, the proposal
gets the campaign name as its label.

### Add candidates

Add candidates for the new campaign, as the
[quickstart](quickstart.md#add-a-codebase-a-publish-policy-and-a-candidate)
does. [Candidates](scheduling.md#candidates) lists the fields a candidate
can set.
