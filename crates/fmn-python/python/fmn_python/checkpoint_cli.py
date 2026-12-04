"""Checkpoint options for the existing ordered multi-scene console route."""
from pathlib import Path

CHECKPOINT_VALUES = frozenset({"--checkpoint", "--clip-checkpoint-dir", "--resume-key",
                               "--checkpoint-input"})
CHECKPOINT_HELP = """Resumable batches:
  fmn-python SOURCE.py --write_all --checkpoint progress.json --resume-key INPUTS
  fmn-python SOURCE.py --write_all --checkpoint progress.json --resume-key INPUTS --resume

The same options work with multiple explicitly named scenes. Keep all render
options and the scene selection/order unchanged when resuming. INPUTS is your
version for scene code and assets: change it when inputs for completed scenes
change. The checkpoint is not a certified input closure or source-code cache.
Completed artifacts are hash-verified and reused without constructing their
scenes; only failed, cancelled and unattempted scenes render again. Progress is
saved before observers run. A changed/missing output or an unrecorded existing
output is an error, never permission to overwrite. Use a new output directory
and checkpoint for a new input version. Keep the journal outside frame folders.
Add --checkpoint-input FILE for each local helper, data or asset file whose
content must stay unchanged on resume. Repeat the option to declare more files.
Files are snapshotted before source import/discovery and checked again before
reusing or recording completed work. A changed or missing input refuses recovery.
Files must be existing regular files; symlink files, directories and special
files are refused. Each declared path must keep resolving to the same file.
Paths and content hashes bind the plan; option order
and repeated paths do not change it. This explicit list does not discover all
scene dependencies or establish certification. Keep --resume-key for inputs
you have not listed. Omitting --checkpoint-input preserves key-only recovery.
With --save-last-frame, batches checkpoint the primary and final PNG together.
Both must still match before a completed scene is skipped. Keep
the journal and its lock outside BOTH outputs. Paired and single-output plans
are distinct; certification does not support recovery. --subdivide can recover
completed whole-scene collections, with or without --workers: every clip and
optional final PNG is verified before any unfinished scene starts. Partial
collections remain no-clobber errors and require within-scene recovery instead.
With --workers, the parent owns the same durable journal and verifies every
completed artifact before launching pending jobs. Entry-source bytes and cwd
must also match; worker count and timeout may change. Reused scene names appear
in the robot receipt. Sequential and parallel checkpoint plans are distinct.

To recover INSIDE unfinished scenes, choose --clip-checkpoint-dir DIRECTORY
alone or together with --checkpoint. It requires --workers and --subdivide,
with the same --resume-key INPUTS and explicit --resume on retries. Each job gets
an existing per-clip journal; saved clips are verified and commands replay to rebuild
state without rasterizing/encoding the saved prefix. With the prefix mode alone,
Python side effects repeat even for completed scenes; the reused list is empty.
Named scene batches, --write_all and --jobs-file are supported. --save-last-frame
adds an adjacent final PNG with a separate durable receipt. Completed final
images are verified and reused; absent images are captured after scene replay.
Unrecorded existing images are refused, including after a publication-to-journal
crash. Certification and FMTL do not combine with this mode. Keep the state
directory outside every clip collection AND final image; missing journals never
authorize existing outputs.
Use BOTH --checkpoint FILE and --clip-checkpoint-dir DIRECTORY from the initial
run for two-level recovery: verified completed scenes are skipped entirely;
only unfinished scenes replay their saved prefix. The reused list names the
whole-scene skips. CLI discovery still imports the source in a separate process;
skipping a scene does not promise to suppress module-level side effects.
Keep FILE and its lock outside DIRECTORY and all outputs. Both journal locations
are bound into the plans: retain both, and do not add/remove a recovery mode on
resume. A missing terminal batch receipt still requires scene replay, even if
all child clips exist. Missing journals and unrecorded artifacts are not adopted.
A shared --batch-timeout or per-job --job-timeout retains durably journaled clips.
"""


def take_checkpoint_options(arguments, value_flags, *, cancellation=None):
    """Consume only our switches, preserving native option/value token pairs."""
    remaining, found, index = [], {}, 0
    while index < len(arguments):
        value = arguments[index]
        if value in CHECKPOINT_VALUES or value == "--resume":
            if value in found and value != "--checkpoint-input":
                raise ValueError(value + " must not be repeated")
            if value == "--resume":
                found[value] = True
                index += 1
                continue
            if index + 1 >= len(arguments):
                raise ValueError(value + " requires a value")
            if value == "--checkpoint-input":
                found.setdefault(value, []).append(arguments[index + 1])
            else:
                found[value] = arguments[index + 1]
            index += 2
        elif value in value_flags:
            remaining.extend(arguments[index:index + 2])
            index += 2
        else:
            remaining.append(value)
            index += 1
    if not found:
        return remaining, {}
    modes = [flag for flag in ("--checkpoint", "--clip-checkpoint-dir") if flag in found]
    if not modes or "--resume-key" not in found:
        raise ValueError("batch recovery requires --checkpoint PATH, "
                         "--clip-checkpoint-dir DIRECTORY, or both, and --resume-key INPUTS")
    key = found["--resume-key"]
    if not key or len(key.encode("utf-8")) > 4096:
        raise ValueError("--resume-key must contain 1 to 4096 UTF-8 bytes")
    result = {"resume_key": key, "resume": bool(found.get("--resume"))}
    for mode in modes:
        path = found[mode]
        if not path or "\0" in path:
            raise ValueError(mode + " must be a nonempty path without NUL")
        # Source module code may chdir. Preserve the leaf so the journal owner
        # can reject a symlink rather than resolving it into an overwrite target.
        result[mode[2:].replace("-", "_")] = Path(path).absolute()
    if "--checkpoint-input" in found:
        from .batch_checkpoint import _checkpoint_inputs

        # Source imports and discovery can execute authored code, including
        # chdir and input writes. Carry this original snapshot into the owner
        # instead of rebuilding its identity after those effects have run.
        result["checkpoint_inputs"] = _checkpoint_inputs(
            found["--checkpoint-input"], cancellation=cancellation)
    return remaining, result
