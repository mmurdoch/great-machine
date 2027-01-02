# Great Machine

A local, read-only dashboard of issue progress across GitHub.com repositories: closures,
and the open issues whose labels say they need a person, are in progress or are available. A
Rust backend on this computer reads GitHub with your GitHub CLI account and serves a
TypeScript frontend on a loopback address.

## Windows prerequisites

| Tool | Notes |
| --- | --- |
| [Git](https://git-scm.com/download/win) | To clone the repository. |
| [Rust](https://rustup.rs/), stable `x86_64-pc-windows-msvc` | Needs the next item. |
| [Visual Studio Build Tools](https://visualstudio.microsoft.com/downloads/) | Select **Desktop development with C++**. |
| [Node.js](https://nodejs.org/) 22.18 or later | Builds the frontend. |
| [GitHub CLI](https://cli.github.com/) | Supplies the account and credential. |
| Google Chrome | The supported browser; also used by tests and measurement. |

## Sign in to GitHub

```powershell
gh auth login --hostname github.com
gh auth status
```

The application uses whichever GitHub.com account is active in the CLI. Private
repositories need a credential that can read their issues (the CLI's default `repo` scope
does). The token stays in the CLI's credential store: the application holds it only in
memory and never writes it to its database, its responses or its output.

## Build, run and open

From a fresh checkout, in the repository folder:

```powershell
npm ci
npm start
```

`npm start` builds the frontend and a release build of the backend, then runs it until
Ctrl+C. Open it from another terminal:

```powershell
Start-Process http://127.0.0.1:8765
```

Choose **Repositories...** and add repositories. To use another port or data folder, run
`npm run build:web` and then `cargo run --release -- --port 9000 --data-dir D:\great-machine`.

## Choose the labels

Choose **Labels...** to set the GitHub issue label that denotes each state. The labels
apply to every repository and account, and letter case does not matter.

| State | Default label |
| --- | --- |
| Needs Human Attention | `needs human` |
| In Progress | `in progress` |
| Available | `ready` |

Changing a label reloads every repository. Only Needs Human Attention issues are listed; the
other states are counted.

Earlier versions always used `wayfinder:grilling` for Needs Human Attention. To keep using
it, enter it as that state's label.

## Your data

Selections, labels, issue titles and issue history, including those of private repositories, are
stored in `%LOCALAPPDATA%\GreatMachine`. The application restricts that folder to your
Windows account and SYSTEM. Removing a repository deletes its stored data; deleting the
folder resets the application.

## Reading the figures

- The period is 7, 30 or 90 calendar dates in your time zone, including today.
- `—` means unknown, never zero. **Incomplete** means some selected data is not included;
  **Stale** means the latest update failed and last-known data is shown.
- A repository is hidden whenever your access to it has not been confirmed within 30
  seconds. Account switches and permission changes are noticed by polling, so detection is
  not instantaneous.
- Updates normally appear within 10 seconds. This is a target, not a guarantee: GitHub
  availability and rate limits come first.
- A large repository loads its history in the background over a few minutes. Until then,
  figures that depend on history are marked **Incomplete** or shown as unknown.

### When a change since period start is unknown

The application only shows a signed change when it can account for every issue:

- Issues and pull requests share one number sequence. A missing number that the application
  never observed, such as an issue deleted before first use **or a number used by a GitHub
  Discussion**, makes that repository's baseline unavailable.
- Renaming or deleting a state's label on GitHub leaves history that no longer agrees with
  the issue's current labels.
- After a different label is chosen for a state, the application cannot tell whether an issue
  that has since been deleted or transferred carried the new one. The same applies to In
  Progress and Available for issues removed before an upgrade from a version that did not
  count them.
- Deletion of the highest-numbered item before the application first saw it cannot be
  detected at all, so it does not make a baseline unavailable.

## Automated tests

After cloning, download the dependencies once:

```powershell
npm ci
cargo fetch --locked
```

Then one command runs everything, offline and without GitHub credentials, against a
simulated GitHub:

```powershell
npm test
```

## Workload and freshness measurement

```powershell
npm run measure
```

This takes about five minutes, uses ports chosen by the system and overwrites
[the recorded results](docs/workload-measurement.md).

## Checking account and identity failures by hand

The controlled server runs the real application against a simulated GitHub, without your
credentials:

```powershell
npm run build:web
cargo run --example controlled_server
```

Open <http://127.0.0.1:8766>. In a second terminal:

```powershell
function Send-Control($command) {
  Invoke-RestMethod http://127.0.0.1:8767/control -Method Post -Body ($command | ConvertTo-Json)
}
Send-Control @{ action = 'switch_account'; login = 'hubot' }    # another account
Send-Control @{ action = 'switch_account'; login = 'octocat' }  # the original account
Send-Control @{ action = 'switch_account' }                     # signed out
Send-Control @{ action = 'fail'; path = '/user' }               # identity cannot be verified
Send-Control @{ action = 'recover' }
```

A switch or sign-out is noticed within a few seconds. A verification failure with an
unchanged credential is noticed at the next verification, within about 30 seconds. After
either, the previous account's data disappears from the page, and
`http://127.0.0.1:8766/api/dashboard` no longer returns it.
