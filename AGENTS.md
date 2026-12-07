# Pull request reviews

- CodeRabbit and Cursor Bugbot review each pull request.
- CodeRabbit writes some findings only in the summary of its review, without a review thread. A count of the unresolved threads does not find them.
- Before you report that no finding is open, read these three places for the newest commit:
  - The review threads. Include a resolved thread in which a bot wrote the last comment.
  - The summary of each review: `gh api repos/jetkvm/os-services/pulls/<number>/reviews`.
  - The plain comments of the pull request.
- Fix each finding, or give the reason for no change. A finding without a thread has no place for a reply, so report it to the owner of the pull request.
- A check that passed applies only to the commit that it ran on. After a push, wait until the bots complete their review of the new commit.
