# From idea to release: open source on a local forge

How a public project can be developed on a local anvil and shared on GitHub. This is how anvil itself is built.
Anvil is where the work happens. GitHub is the front door: it shows the code, takes reports from outside and
carries the releases.

```mermaid
flowchart TD
    user["Someone opens a GitHub issue"] --> triage{"Owner accepts it?"}
    triage -- no --> reply["Reply or close on GitHub"]
    triage -- yes --> issue["Anvil issue"]
    owner["Owner or agent has an idea"] --> issue

    subgraph local["Local machine: anvil and drover"]
        issue --> lane["Agent works on a feature branch"]
        lane --> pr["Anvil pull request"]
        pr --> checks{"Checks pass?"}
        checks -- no --> lane
        checks -- yes --> review{"Review passes?"}
        review -- no --> lane
        review -- yes --> staging["Squash-merge into staging"]
        promote{"Owner approves the snapshot?"} -- yes --> main["Merge promotion/sha into main"]
    end

    staging --> scan["Leak scan of the branch tip"]
    main --> scan
    scan -- "clean" --> mirror["GitHub mirror"]
    scan -- "secret found" --> stop["Nothing is pushed"]
    mirror --> ci["GitHub Actions"]
    ci -- "from staging" --> pre["Prerelease build-staging-sha7"]
    ci -- "ci and nightly green on a staging commit" --> promote
    ci -- "from main" --> rel["Release build-sha7"]
    rel --> update["Users run self-update"]
```

## The steps

1. **Report.** Issues are welcome on GitHub. The owner reads each one and carries the accepted ones over to anvil by
   hand. Text from a stranger is not given to an agent before the owner has read it.
2. **Build.** An agent works on a feature branch and opens a pull request in anvil. Feature branches are not mirrored.
3. **Check.** The required checks must pass on the pull request's live head commit. A new commit needs new checks.
4. **Review.** A second agent or a person reads the change. Findings go back to step 2.
5. **Merge.** Anvil squashes the branch into one commit on `staging`.
6. **Mirror.** `staging` is pushed to GitHub after a leak scan, and so is `main` after each promotion. A hit stops the
   push. The scan reads only the files at the branch tip, not older commits.
7. **Promote.** The candidate is a snapshot: one `staging` commit whose `ci.yml` and `nightly.yml` runs are green on
   GitHub. It goes to `main` through a pull request from `promotion/<sha>`, and the owner approves that exact commit
   against the current `main`. Drover prepares the snapshot. `staging` can move on in the meantime.
   A run that failed only because GitHub had no runner for it is retried by itself, up to four times over about five
   hours; after that, re-run its failed jobs by hand.
8. **Release.** GitHub Actions builds the binaries, signs and notarizes the macOS one (not for `staging` prereleases),
   then makes `SHA256SUMS`. `anvil self-update` checks the sums before it swaps the binary. The owner can also tag a
   commit on `main` as a [milestone release](../CONTRIBUTING.md#milestone-releases).

Step 7 is the guarded promotion, which a repo opts into with a `promotion.json`; see
[guarded staging snapshots](../README.md#guarded-staging-snapshots). Without it, anvil does not look at the GitHub runs:
the owner promotes with a plain pull request from `staging` into `main`, merged with `--allow-main`.

## Who does what

| Part | Tool |
|---|---|
| Issues, pull requests, protected branches, merges | anvil |
| Queue, agents, reviews, mirroring, promotion snapshots | [drover](https://github.com/jirathip-dev/drover) |
| Agent sessions | [shed](https://github.com/jirathip-dev/shed) |
| Checks | [gatekeeper](https://github.com/jirathip-dev/gatekeeper) |
| Public code, outside issues, security reports, releases | GitHub |

Only anvil is required. The checks can come from any script, and `anvil mirror` can push by hand.

## Set it up for your own project

Run this in a clone of your project that has a `main` branch, with `anvil serve` running:

```sh
anvil repos create demo
git branch staging main                                     # skip this if you already have a `staging` branch
git push http://127.0.0.1:7781/git/demo.git main staging    # seed both branches in one push
anvil repos protect demo --require-check gatekeeper         # `main`, `master` and `staging` are protected by default
anvil mirror demo https://github.com/example/demo.git --branch staging
anvil mirror demo https://github.com/example/demo.git --branch main
```

- Seed both branches in that first push. Once the repo has a branch, anvil refuses to create `staging` by direct push
  unless you give the [owner token](commands.md#branch-protection).
- Check the existing history for secrets before the first mirror, for example with
  [gitleaks](https://github.com/gitleaks/gitleaks). The mirror pushes every commit, so a token that was added and later
  removed is published even though the leak scan passes.

On GitHub:

- Leave the mirrored branches unprotected, or the mirror push can be refused. Anvil already protects them.
- Turn on private vulnerability reporting, so a security hole is not reported in a public issue.
- Turn on secret scanning and push protection as a second net behind anvil's leak scan. A false match also stops the
  mirror until you clear it on GitHub.
- Say in `CONTRIBUTING.md` where development happens and whether pull requests are by invitation.

See [branch protection](commands.md#branch-protection) and [mirrors](commands.md#mirrors) for the details.
