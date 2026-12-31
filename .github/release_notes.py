"""Print a release's notes in Markdown: the messages of its commits, oldest first.

Usage: release_notes.py REVISION

REVISION is the release's commit or tag. Its commits are those since the release before
it, so the clone needs its history and its tags.
"""

import re
import subprocess
import sys


def git(*arguments: str) -> str:
    """Run a git command and return what it prints."""
    return subprocess.run(
        ["git", *arguments], check=True, stdout=subprocess.PIPE, text=True
    ).stdout


def to_markdown(message: str) -> str:
    """Turn a commit message into a section: its title as the heading, then its body."""
    message = re.sub(r"(?mi)^co-authored-by:.*$", "", message)
    # `v<version>` would lose its end as an unknown HTML tag. Code spans are left as is:
    # a backslash shows in them.
    message = re.sub(r"(`[^`]*`)|<", lambda found: found[1] or r"\<", message)
    title, _, body = message.partition("\n")
    # GitHub keeps line breaks, so lines wrapped for git are joined again. A blank line
    # or a list item starts a new one.
    body = re.sub(r"(?<!\n)\n(?!\n| *- ) *", " ", body.strip())
    return f"### {title}\n\n{body}".strip()


def main() -> None:
    revision = sys.argv[1]
    # From the parent, as the release itself may be tagged already.
    previous = git("describe", "--tags", "--abbrev=0", f"{revision}^").strip()
    log = git(
        "log", "--reverse", "--no-merges", "-z", "--format=%B", f"{previous}..{revision}"
    )
    # Each message ends with a NUL, the last one too.
    messages = [message.strip() for message in log.split("\0")[:-1]]
    print(
        "\n\n".join(
            to_markdown(message)
            for message in messages
            # The commit that only changes the version says nothing new.
            if not re.match(r"Release [\d.]+(\n|$)", message)
        )
    )


if __name__ == "__main__":
    main()
