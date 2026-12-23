@0xa1e7c747dbf99b93;

# The operation set, and the one place it is written down.
#
# Every verb this tracker offers reaches a caller through three surfaces: the
# command line, the control socket, and the MCP tool list. Each was declared in
# its own file in its own idiom, so a verb could exist on one and not the others,
# and repeatedly did: `vote` shipped on the command line alone, `append` had no
# socket method for as long as the socket existed, and a test asserting
# `issue/fold` was an unknown method became wrong the day fold got one.
#
# Nothing detected any of that. The reference-completeness tests covered the docs
# and not the surfaces, so the docs stayed honest about a surface set that was not.
#
# So the set lives here and the surfaces are checked against it. A verb added to
# this file that no socket method serves is a failing test naming the gap, and a
# verb added to a surface but not here is the same. Written in Cap'n Proto because
# a schema is the artefact a non-Rust client can read too; the wire formats are
# unchanged, and this file is not compiled into the build.
#
# The names are the contract. `cli` is the subcommand, `socket` the JSON-RPC
# method, `mcp` the tool. An empty `mcp` means the verb is deliberately absent
# from the tool list, and the reason belongs in `note`.

struct Operation {
  # One verb, named on each surface that carries it.

  cli @0 :Text;
  # Subcommand name, as clap spells it. Empty for an operation the command line
  # reaches through a flag on another verb rather than a verb of its own: the tool
  # `vissue_org` is `show --org`, and a tool cannot take a flag. The reason goes in
  # `note`, as with any empty surface.

  socket @1 :Text;
  # Control-socket method, or empty when the verb has none.

  mcp @2 :Text;
  # MCP tool name, or empty when the verb is deliberately not a tool.

  mutates @3 :Bool;
  # Whether the verb changes a file. A mutating verb must reach every surface,
  # because a caller that has to leave the socket for one write puts a hole in the
  # change stream exactly where that write was. A reading verb is held to the
  # surfaces it claims and not to all of them: several are absent from the socket
  # today, and the schema records that rather than pretending otherwise.

  aliases @7 :List(Text);
  # Other names the command line answers to for this verb: one verb under two
  # spellings, taking the same flags either way. A subcommand that merely does a
  # similar job with fewer flags is not this -- it is its own row with
  # `shorthandFor` set -- because a row of ten fields would then answer for a verb
  # that accepts three.

  shorthandFor @8 :Text;
  # The operation this verb is a narrower spelling of, empty for the ordinary case.
  # `q` is a shorthand for `create`: it takes three of create's fields and prints
  # only the id. A shorthand needs no surface of its own, because everything it can
  # do the operation it names can do, and that is checked rather than asserted --
  # the named operation has to exist, has to reach the socket if this one mutates,
  # and has to take every field this one takes. A mutating verb that reaches no
  # surface and names nothing is a hole in the change stream, which is the thing
  # this field must not become an excuse for.

  local @6 :Bool;
  # True for a verb that only makes sense in the process it is typed into: the
  # terminal UI, the HUD, shell completions, the man page, the server's own
  # lifecycle. These have no remote surface and are not gaps. Recorded so that
  # every subcommand appears here, because a verb the schema does not mention is a
  # verb no check can see, which is how a new one would arrive unnoticed.

  note @4 :Text;
  # Why a surface is empty, when one is. Empty otherwise.

  fields @5 :List(Field);
  # The fields the verb takes, each named on the surfaces that carry it.
  #
  # Naming a verb per surface stops the verb going missing. It says nothing about
  # the surfaces disagreeing on what to call a field, which is the next way this
  # drifts, and it had already happened: `vote` takes `--for` on the command line
  # and `choice` as a tool argument, and MCP `create` could set neither a deadline
  # nor a scheduled date that the subcommand has always taken.
  #
  # Positional arguments are not in here. `create` and `reject` take their title
  # positionally, and the first version of this list said `title` for both because
  # it was written from memory rather than from the parser.
}

struct Field {
  # One field of one verb, named per surface.
  #
  # Two names rather than one, because some divergence is forced rather than
  # sloppy: `--type` cannot be a Rust field called `type`, and `--for` cannot be a
  # field called `for`, since both are keywords. Recording the pair is honest about
  # that, where a single canonical name would either lie or forbid the flag.

  cli @0 :Text;
  # Flag name without the leading dashes, empty when the surface does not take it
  # or takes it positionally.

  tool @1 :Text;
  # MCP argument name, empty when the tool deliberately does not take it.

  socket @2 :Text;
  # Control-socket parameter name, empty when the method does not take it.

  note @3 :Text;
  # Why a surface is empty, or why the names differ. Empty when they agree.

  toolType @4 :Text;
  # The Rust type of the tool argument, empty when the tool does not take it.

  socketType @5 :Text;
  # The Rust type of the socket parameter, empty when the method does not take it.
  #
  # Recorded per surface rather than once, because two of them genuinely differ and
  # forcing one name over both would be a lie. `priority` is `Option<String>` as a
  # tool argument and `Option<char>` on the socket; `force` is `Option<bool>` and
  # `bool`. What this catches is a type changing on one side, which is the failure a
  # name check cannot see: a field going from a number to a string keeps its name.

  omittable @6 :Bool;
  # Whether a caller may leave this out on the wire, whatever the Rust type says.
  # `Option<T>` says it already. A plain `bool` behind serde's `default` says the
  # same thing and the type does not show it, so `force` and `dry_run` read as
  # required while every caller omits them. Recorded because what a caller must send
  # is the contract, and the Rust spelling is only evidence about it.
}


const globalFlags :List(Text) = [
  # Flags clap puts on every subcommand. Named once here rather than repeated on
  # forty rows, so the reverse check can subtract them and a per-verb row stays
  # about what the verb actually takes.
  "root", "prefix", "no-route", "in-repo", "help", "version"
];

const operations :List(Operation) = [
  ( cli = "create", socket = "issue/create", mcp = "vissue_create", mutates = true, local = false,
    aliases = [],
    note = "",
    fields = [
      ( cli = "", tool = "title", socket = "title", note = "no flag: the command line takes it as a positional argument, which is why the schema recorded every flag of this verb and not the parameter it is about", toolType = "String", socketType = "String" ),
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "String", socketType = "String" ),
      ( cli = "priority", tool = "priority", socket = "priority", note = "", toolType = "Option<String>", socketType = "Option<char>" ),
      ( cli = "type", tool = "issue_type", socket = "issue_type", note = "the flag cannot be a Rust field of that name, which is a keyword", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "tags", tool = "tags", socket = "tags", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "parent", tool = "parent", socket = "parent", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "id", tool = "", socket = "", note = "command line only: keep a caller-supplied id instead of minting one; the other surfaces still mint", toolType = "", socketType = "" ),
      ( cli = "body", tool = "body", socket = "body", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "deadline", tool = "deadline", socket = "deadline", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "scheduled", tool = "scheduled", socket = "scheduled", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "body-file", tool = "", socket = "", note = "no tool argument: a path resolves on the host running the server, not the caller's", toolType = "", socketType = "" ),
      ( cli = "", tool = "", socket = "agent", note = "socket only: it overrides the identity the connection was opened with, which the other surfaces take from the environment", toolType = "", socketType = "Option<String>" ),
      ( cli = "quiet", tool = "", socket = "", note = "command line only: it trims the output to the id, and a caller reading a field does not need it", toolType = "", socketType = "" ),
      ( cli = "encrypt", tool = "", socket = "", note = "command line only: store the issue as append-only encrypted chunks under issues/<id>.sealed/ instead of plaintext org", toolType = "", socketType = "" ),
      ( cli = "scope", tool = "", socket = "", note = "command line only: encryption scope name when --encrypt is set", toolType = "", socketType = "" ),
      ( cli = "files", tool = "files", socket = "files", note = "", toolType = "Option<Vec<String>>", socketType = "Option<Vec<String>>", omittable = true ),
      ( cli = "effort", tool = "effort", socket = "effort", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true )
    ] ),
  ( cli = "q", socket = "", mcp = "", mutates = true, local = false,
    aliases = [], shorthandFor = "create",
    note = "quick capture: a subcommand of its own rather than an alias of create, because it takes a subset of create's fields and prints only the id. No socket method or tool of its own, because create reaches both and takes every field this takes.",
    fields = [
      ( cli = "project", tool = "", socket = "", note = "", toolType = "", socketType = "" ),
      ( cli = "type", tool = "", socket = "", note = "the flag cannot be a Rust field of that name, which is a keyword", toolType = "", socketType = "" ),
      ( cli = "parent", tool = "", socket = "", note = "", toolType = "", socketType = "" ),
      ( cli = "encrypt", tool = "", socket = "", note = "command line only: store the issue encrypted instead of plaintext org", toolType = "", socketType = "" ),
      ( cli = "scope", tool = "", socket = "", note = "command line only: encryption scope name when --encrypt is set", toolType = "", socketType = "" )
    ] ),
  ( cli = "update", socket = "issue/update", mcp = "vissue_update", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" ),
      ( cli = "state", tool = "state", socket = "state", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "priority", tool = "priority", socket = "priority", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "block", tool = "block", socket = "block", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "unblock", tool = "unblock", socket = "unblock", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "weight", tool = "weight", socket = "weight", note = "", toolType = "Option<f64>", socketType = "Option<f64>" ),
      ( cli = "edge", tool = "edge", socket = "edge", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "tag", tool = "", socket = "", note = "command line only: an agent at a shell tags with -t, as create takes tags; the remote surfaces set tags through create", toolType = "", socketType = "" ),
      ( cli = "untag", tool = "", socket = "", note = "command line only, as tag", toolType = "", socketType = "" ),
      ( cli = "if-state", tool = "if_state", socket = "if_state", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "if-gen", tool = "if_gen", socket = "if_gen", note = "", toolType = "Option<u64>", socketType = "Option<u64>" ),
      ( cli = "", tool = "", socket = "agent", note = "socket only: it overrides the identity the connection was opened with, which the other surfaces take from the environment", toolType = "", socketType = "Option<String>" ),
      ( cli = "files", tool = "files", socket = "files", note = "", toolType = "Option<Vec<String>>", socketType = "Option<Vec<String>>", omittable = true ),
      ( cli = "effort", tool = "effort", socket = "effort", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true )
    ] ),
  ( cli = "claim", socket = "issue/claim", mcp = "vissue_claim", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" ),
      ( cli = "force", tool = "force", socket = "force", note = "", toolType = "Option<bool>", socketType = "bool" , omittable = true ),
      ( cli = "", tool = "", socket = "agent", note = "socket only: it overrides the identity the connection was opened with, which the other surfaces take from the environment", toolType = "", socketType = "Option<String>" )
    ] ),
  ( cli = "release", socket = "issue/release", mcp = "vissue_release", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "holder", tool = "holder", socket = "holder", note = "", toolType = "String", socketType = "String" ),
      ( cli = "older-than", tool = "older_than", socket = "older_than", note = "", toolType = "Option<i64>", socketType = "Option<i64>" ),
      ( cli = "dry-run", tool = "dry_run", socket = "dry_run", note = "", toolType = "Option<bool>", socketType = "bool" , omittable = true ),
      ( cli = "why", tool = "why", socket = "why", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "", tool = "", socket = "agent", note = "socket only: it overrides the identity the connection was opened with, which the other surfaces take from the environment", toolType = "", socketType = "Option<String>" )
    ] ),
  ( cli = "note", socket = "issue/note", mcp = "vissue_note", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" ),
      ( cli = "", tool = "text", socket = "text", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" )
    ] ),
  ( cli = "append", socket = "issue/append", mcp = "vissue_append", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" ),
      ( cli = "text", tool = "text", socket = "text", note = "", toolType = "String", socketType = "String" ),
      ( cli = "file", tool = "", socket = "", note = "no tool argument: a path resolves on the host running the server, not the caller's", toolType = "", socketType = "" ),
      ( cli = "", tool = "", socket = "agent", note = "socket only: it overrides the identity the connection was opened with, which the other surfaces take from the environment", toolType = "", socketType = "Option<String>" )
    ] ),
  ( cli = "satchel", socket = "", mcp = "vissue_satchel", mutates = false, local = true,
    note = "packs a slice of the tracker into a directory somebody else opens; it writes outside the corpus rather than to it, and sealing or checking one needs no tracker at all, which is why the receiver can run it",
    fields = [
      ( cli = "out", tool = "out", socket = "", note = "where to write the satchel; absent on the command line when sealing or checking one instead", toolType = "String", socketType = "" ),
      ( cli = "project", tool = "projects", socket = "", note = "the command line repeats the flag where the tool takes a list", toolType = "Option<Vec<String>>", socketType = "" ),
      ( cli = "issue", tool = "issues", socket = "", note = "the command line repeats the flag where the tool takes a list", toolType = "Option<Vec<String>>", socketType = "" ),
      ( cli = "seal", tool = "", socket = "", note = "the tool splits this into its own name because a tool argument that changes what the verb does is a second verb", toolType = "", socketType = "" ),
      ( cli = "verify", tool = "", socket = "", note = "the tool splits this into its own name for the same reason as seal", toolType = "", socketType = "" )
    ] ),
  ( cli = "", socket = "", mcp = "vissue_satchel_seal", mutates = false, local = true,
    note = "the seal half of satchel, which the command line spells as a flag",
    fields = [
      ( cli = "", tool = "dir", socket = "", note = "", toolType = "String", socketType = "" )
    ] ),
  ( cli = "", socket = "", mcp = "vissue_satchel_verify", mutates = false, local = true,
    note = "the check half of satchel, which the command line spells as a flag",
    fields = [
      ( cli = "", tool = "dir", socket = "", note = "", toolType = "String", socketType = "" )
    ] ),
  ( cli = "refile", socket = "issue/refile", mcp = "vissue_refile", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" ),
      ( cli = "to", tool = "to", socket = "to", note = "", toolType = "String", socketType = "String" )
    ] ),
  ( cli = "reject", socket = "issue/reject", mcp = "vissue_reject", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" ),
      ( cli = "to", tool = "to", socket = "to", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "reason", tool = "reason", socket = "reason", note = "", toolType = "Option<String>", socketType = "Option<String>" )
    ] ),
  ( cli = "resolve", socket = "issue/resolve", mcp = "vissue_resolve", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" ),
      ( cli = "", tool = "state", socket = "state", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" ),
      ( cli = "state", tool = "state", socket = "state", note = "", toolType = "String", socketType = "String" )
    ] ),
  ( cli = "vote", socket = "issue/vote", mcp = "vissue_vote", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" ),
      ( cli = "for", tool = "choice", socket = "choice", note = "the flag cannot be a Rust field of that name, which is a keyword", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "", tool = "", socket = "agent", note = "socket only: it overrides the identity the connection was opened with, which the other surfaces take from the environment", toolType = "", socketType = "Option<String>" ),
      ( cli = "json", tool = "", socket = "", note = "the ballot rows as JSON, reads only; the remote surfaces answer in structure already", toolType = "", socketType = "" ),
      ( cli = "used", tool = "", socket = "", note = "command line only: the deeds this ballot drew on, or none", toolType = "", socketType = "" ),
      ( cli = "confidence", tool = "", socket = "", note = "command line only: the probability in (0, 1] that the choice is the outcome", toolType = "", socketType = "" ),
      ( cli = "rev", tool = "rev", socket = "", note = "the revision this ballot judged; a tally with rev counts only that revision. Absent from the socket, which still casts and reads without one", toolType = "Option<String>", socketType = "" ),
      ( cli = "withdraw", tool = "", socket = "", note = "command line only: take back this identity's ballot; the logbook keeps what it was", toolType = "", socketType = "" )
    ] ),
  ( cli = "deed", socket = "issue/deed", mcp = "vissue_deed", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it as they spell every other id", toolType = "String", socketType = "String" ),
      ( cli = "add", tool = "add", socket = "add", note = "repeatable on the command line; a list on the two remote surfaces, and absent on both lists is the read", toolType = "Option<Vec<String>>", socketType = "Vec<String>", omittable = true ),
      ( cli = "remove", tool = "remove", socket = "remove", note = "repeatable on the command line; a list on the two remote surfaces, and absent on both lists is the read", toolType = "Option<Vec<String>>", socketType = "Vec<String>", omittable = true )
    ] ),
  ( cli = "target", socket = "issue/target", mcp = "vissue_target", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "positional on the command line and optional: a target record is named by repo and branch, and the remote surfaces spell the issue the way they spell every other id", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "repo", tool = "repo", socket = "repo", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "branch", tool = "branch", socket = "branch", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "mode", tool = "mode", socket = "mode", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "lease", tool = "lease", socket = "lease", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "quorum", tool = "quorum", socket = "quorum", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "landers", tool = "landers", socket = "landers", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "check", tool = "checks", socket = "checks", note = "repeatable on the command line; a list on the two remote surfaces", toolType = "Option<Vec<String>>", socketType = "Vec<String>", omittable = true ),
      ( cli = "owned", tool = "owned", socket = "owned", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "fork", tool = "fork", socket = "fork", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "mirror", tool = "mirrors", socket = "mirrors", note = "repeatable on the command line; a list on the two remote surfaces", toolType = "Option<Vec<String>>", socketType = "Vec<String>", omittable = true ),
      ( cli = "add", tool = "add", socket = "add", note = "repeatable on the command line; a list on the two remote surfaces", toolType = "Option<Vec<String>>", socketType = "Vec<String>", omittable = true ),
      ( cli = "remove", tool = "remove", socket = "remove", note = "repeatable on the command line; a list on the two remote surfaces", toolType = "Option<Vec<String>>", socketType = "Vec<String>", omittable = true ),
      ( cli = "from", tool = "from", socket = "from", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "to", tool = "to", socket = "to", note = "", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "land-target", tool = "land_target", socket = "land_target", note = "the flag spells the land field; the remote surfaces use a field name", toolType = "Option<String>", socketType = "Option<String>", omittable = true ),
      ( cli = "org", tool = "org", socket = "org", note = "", toolType = "Option<bool>", socketType = "Option<bool>", omittable = true )
    ] ),
  ( cli = "recall", socket = "issue/recall", mcp = "vissue_recall", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "no flag: the command line takes it as a positional argument", toolType = "String", socketType = "String" ),
      ( cli = "depth", tool = "depth", socket = "depth", note = "", toolType = "Option<usize>", socketType = "Option<usize>" ),
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" ),
      ( cli = "deeds-only", tool = "", socket = "", note = "a shell-substitutable list of accessions, which the remote surfaces already carry as a field of the structure they answer with", toolType = "", socketType = "" ),
      ( cli = "excerpts", tool = "excerpts", socket = "excerpts", note = "splice in what each input concluded, which lives in its body rather than in the deed it named", toolType = "Option<bool>", socketType = "bool", omittable = true ),
      ( cli = "lines", tool = "", socket = "", note = "with excerpts, a line cap for this one call; the socket and the tool keep 40", toolType = "", socketType = "" ),
      ( cli = "chars", tool = "", socket = "", note = "with excerpts, a character cap for this one call; the socket and the tool keep 4000", toolType = "", socketType = "" )
    ] ),
  ( cli = "consensus", socket = "issue/consensus", mcp = "vissue_consensus", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "no flag: the command line takes it as a positional argument", toolType = "String", socketType = "String" ),
      ( cli = "children", tool = "children", socket = "children", note = "roll up over the issue's children instead of its own ballots", toolType = "Option<bool>", socketType = "bool", omittable = true ),
      ( cli = "gate", tool = "", socket = "", note = "an exit status for a shell hook; the remote surfaces answer with the settling in the structure and a caller there decides for itself", toolType = "", socketType = "" ),
      ( cli = "quorum", tool = "", socket = "", note = "a condition on the gate's exit status; the remote surfaces return the agents in the structure and a caller there counts them", toolType = "", socketType = "" ),
      ( cli = "deadline", tool = "", socket = "", note = "when a gate short of its quorum has lapsed: exit 3 and one note; the remote surfaces have no gate, so no deadline", toolType = "", socketType = "" ),
      ( cli = "json", tool = "", socket = "", note = "the socket answers in structure already and the tool answers the prose a reader needs, so neither takes a flag to ask", toolType = "", socketType = "" ),
      ( cli = "trust", tool = "", socket = "", note = "trust rows laid over the configuration, as the seat passes them from its pack; the remote surfaces settle under the tracker's own rows", toolType = "", socketType = "" ),
      ( cli = "susceptibility-of", tool = "", socket = "", note = "per-agent susceptibility laid over the configuration, as the seat passes a persona's anchor; the remote surfaces settle under the tracker's own", toolType = "", socketType = "" ),
      ( cli = "file-dissent", tool = "", socket = "", note = "the one write this verb can make, asked for by name on the command line; the remote surfaces only read", toolType = "", socketType = "" )
    ] ),
  ( cli = "fold", socket = "issue/fold", mcp = "vissue_fold", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "file", socket = "file", note = "the issue being acted on: positional on the command line, and the two remote surfaces spell it differently", toolType = "String", socketType = "String" ),
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "String", socketType = "Option<String>" )
    ] ),
  ( cli = "project", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it reads the [[projection.board]] rows of the vissue.toml under this process's root and writes the mirrors, inboxes and claims files there, which are not tracker files; the tracker changes it makes go through fold and update, which reach the socket. A remote surface has no checkout to write into",
    fields = [
      ( cli = "check", tool = "", socket = "", note = "compare each reachable mirror's stamp against its source instead of writing; exits 1 when one is stale", toolType = "", socketType = "" )
    ] ),
  ( cli = "normalize", socket = "issue/normalize", mcp = "vissue_normalize", mutates = true, local = false,
    note = "",
    fields = [
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "dry-run", tool = "dry_run", socket = "dry_run", note = "", toolType = "Option<bool>", socketType = "bool" , omittable = true )
    ] ),
  ( cli = "agenda", socket = "issue/agenda", mcp = "vissue_agenda", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" ),
      ( cli = "days", tool = "days", socket = "days", note = "", toolType = "Option<i64>", socketType = "Option<i64>" ),
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "Option<String>", socketType = "Option<String>" )
    ] ),
  ( cli = "ancestors", socket = "issue/ancestors", mcp = "vissue_ancestors", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "no flag: the command line takes it as a positional argument, which is why the schema recorded every flag of this verb and not the parameter it is about. The tool spells it issue_id and the socket spells it id", toolType = "String", socketType = "String" ),
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" ),
      ( cli = "depth", tool = "depth", socket = "depth", note = "", toolType = "Option<usize>", socketType = "Option<usize>" )
    ] ),
  ( cli = "backlinks", socket = "issue/backlinks", mcp = "vissue_backlinks", mutates = false, local = false,
    note = "the argument is an issue id or a deed accession, and the corpus decides which: a known id is an issue whatever it looks like. An accession answers with the issues citing it, empty rather than an error when nobody does. The command line and the tool scan every routed tracker for one, since a product has no project of its own; the socket answers over the layout it was started on, as it does for every other verb",
    fields = [
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" )
    ] ),
  ( cli = "body-excerpt", socket = "issue/excerpt", mcp = "vissue_body_excerpt", mutates = false, local = false,
    note = "the method is named for the excerpt and the tool for the body it comes from",
    fields = [
      ( cli = "lines", tool = "", socket = "", note = "a line cap for this one call; the socket and the tool keep 40", toolType = "", socketType = "" ),
      ( cli = "chars", tool = "", socket = "", note = "a character cap for this one call; the socket and the tool keep 4000", toolType = "", socketType = "" ),
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" )
    ] ),
  ( cli = "children", socket = "issue/children", mcp = "vissue_children", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" )
    ] ),
  ( cli = "claims", socket = "issue/claims", mcp = "vissue_claims", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "by", tool = "holder", socket = "holder", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "json", tool = "json", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "Option<bool>", socketType = "" ),
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "Option<String>", socketType = "Option<String>" )
    ] ),
  ( cli = "gen", socket = "events/gen", mcp = "vissue_gen", mutates = false, local = false,
    note = "",
    fields = [] ),
  ( cli = "events", socket = "events/since", mcp = "vissue_events", mutates = false, local = false,
    note = "the method names the sequence it reads from",
    fields = [
      ( cli = "limit", tool = "limit", socket = "limit", note = "", toolType = "Option<usize>", socketType = "Option<usize>" ),
      ( cli = "since", tool = "since", socket = "since", note = "", toolType = "Option<u64>", socketType = "u64" )
    ] ),
  ( cli = "identity", socket = "identity/get", mcp = "vissue_identity", mutates = false, local = false,
    note = "one method answers both identity and whoami",
    fields = [] ),
  ( cli = "whoami", socket = "identity/get", mcp = "vissue_whoami", mutates = false, local = false,
    note = "one method answers both identity and whoami; whoami is the older spelling",
    fields = [] ),
  ( cli = "impact", socket = "issue/impact", mcp = "vissue_impact", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "no flag: the command line takes it as a positional argument, which is why the schema recorded every flag of this verb and not the parameter it is about. The tool spells it issue_id and the socket spells it id", toolType = "String", socketType = "String" ),
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" ),
      ( cli = "depth", tool = "depth", socket = "depth", note = "", toolType = "Option<usize>", socketType = "Option<usize>" )
    ] ),
  ( cli = "list", socket = "issue/list", mcp = "vissue_list", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" ),
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "state", tool = "state", socket = "state", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "unclaimed", tool = "", socket = "", note = "command line only so far: narrows the rows after the frontier is worked out on the whole tracker; the remote surfaces answer the full set and a caller filters the structure", toolType = "", socketType = "" ),
      ( cli = "claimed-by", tool = "", socket = "", note = "command line only so far: narrows the rows after the frontier is worked out on the whole tracker; the remote surfaces answer the full set and a caller filters the structure", toolType = "", socketType = "" ),
      ( cli = "parent", tool = "", socket = "", note = "command line only so far: narrows the rows after the frontier is worked out on the whole tracker; the remote surfaces answer the full set and a caller filters the structure", toolType = "", socketType = "" ),
      ( cli = "tag", tool = "", socket = "", note = "command line only so far: narrows the rows after the frontier is worked out on the whole tracker; the remote surfaces answer the full set and a caller filters the structure", toolType = "", socketType = "" ),
      ( cli = "limit", tool = "", socket = "", note = "command line only so far: narrows the rows after the frontier is worked out on the whole tracker; the remote surfaces answer the full set and a caller filters the structure", toolType = "", socketType = "" )
    ] ),
  ( cli = "projects", socket = "project/list", mcp = "vissue_projects", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" )
    ] ),
  ( cli = "ready", socket = "issue/ready", mcp = "vissue_ready", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" ),
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "unclaimed", tool = "", socket = "", note = "command line only so far: narrows the rows after the frontier is worked out on the whole tracker; the remote surfaces answer the full set and a caller filters the structure", toolType = "", socketType = "" ),
      ( cli = "claimed-by", tool = "", socket = "", note = "command line only so far: narrows the rows after the frontier is worked out on the whole tracker; the remote surfaces answer the full set and a caller filters the structure", toolType = "", socketType = "" ),
      ( cli = "parent", tool = "", socket = "", note = "command line only so far: narrows the rows after the frontier is worked out on the whole tracker; the remote surfaces answer the full set and a caller filters the structure", toolType = "", socketType = "" ),
      ( cli = "tag", tool = "", socket = "", note = "command line only so far: narrows the rows after the frontier is worked out on the whole tracker; the remote surfaces answer the full set and a caller filters the structure", toolType = "", socketType = "" ),
      ( cli = "limit", tool = "", socket = "", note = "command line only so far: narrows the rows after the frontier is worked out on the whole tracker; the remote surfaces answer the full set and a caller filters the structure", toolType = "", socketType = "" )
    ] ),
  ( cli = "related", socket = "issue/related", mcp = "vissue_related", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "no flag: the command line takes it as a positional argument, which is why the schema recorded every flag of this verb and not the parameter it is about. The tool spells it issue_id and the socket spells it id", toolType = "String", socketType = "String" ),
      ( cli = "depth", tool = "depth", socket = "depth", note = "", toolType = "Option<usize>", socketType = "Option<usize>" ),
      ( cli = "format", tool = "format", socket = "", note = "command line only: it chooses a text rendering, and the remote surfaces answer in structure", toolType = "Option<String>", socketType = "" ),
      ( cli = "limit", tool = "limit", socket = "limit", note = "", toolType = "Option<usize>", socketType = "Option<usize>" )
    ] ),
  ( cli = "search", socket = "issue/search", mcp = "vissue_search", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "query", socket = "query", note = "no flag: the command line takes it as a positional argument, which is why the schema recorded every flag of this verb and not the parameter it is about", toolType = "String", socketType = "String" ),
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" ),
      ( cli = "limit", tool = "limit", socket = "limit", note = "", toolType = "Option<usize>", socketType = "Option<usize>" ),
      ( cli = "project", tool = "", socket = "", note = "command line only: search one project's issues, on the tracker that project routes to", toolType = "", socketType = "" )
    ] ),
  ( cli = "find", socket = "", mcp = "", mutates = false, local = false,
    note = "command line only: the issue whose property equals a value. list and search do not answer that, and a remote caller that already holds the corpus can read the property drawer.",
    fields = [
      ( cli = "prop", tool = "", socket = "", note = "KEY=VALUE", toolType = "", socketType = "" )
    ] ),
  ( cli = "show", socket = "issue/show", mcp = "vissue_show", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" ),
      ( cli = "org", tool = "", socket = "", note = "the tool list spells this vissue_org, which is its own row", toolType = "", socketType = "" ),
      ( cli = "all", tool = "", socket = "", note = "command line only: print show for every id, loading each project once", toolType = "", socketType = "" ),
      ( cli = "secrets", tool = "", socket = "", note = "command line only: decrypt and print active attached secrets when a local age identity is available", toolType = "", socketType = "" )
    ] ),
  ( cli = "tree", socket = "issue/tree", mcp = "vissue_tree", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "", tool = "issue_id", socket = "id", note = "no flag: the command line takes it as a positional argument, which is why the schema recorded every flag of this verb and not the parameter it is about. The tool spells it issue_id and the socket spells it id", toolType = "String", socketType = "String" ),
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" ),
      ( cli = "format", tool = "format", socket = "format", note = "", toolType = "Option<String>", socketType = "Option<String>" )
    ] ),
  ( cli = "check", socket = "issue/check", mcp = "vissue_check", mutates = false, local = false,
    note = "",
    fields = [] ),
  ( cli = "count", socket = "issue/count", mcp = "vissue_count", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "ready", tool = "ready", socket = "", note = "", toolType = "Option<bool>", socketType = "" ),
      ( cli = "state", tool = "state", socket = "state", note = "", toolType = "Option<String>", socketType = "Option<String>" )
    ] ),
  ( cli = "cycles", socket = "issue/cycles", mcp = "vissue_cycles", mutates = false, local = false,
    note = "",
    fields = [] ),
  ( cli = "digest", socket = "issue/digest", mcp = "vissue_digest", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "json", tool = "", socket = "", note = "the remote surfaces answer in structure already, so they need no flag to ask for it", toolType = "", socketType = "" ),
      ( cli = "project", tool = "", socket = "", note = "command line only", toolType = "", socketType = "" ),
      ( cli = "quiet", tool = "", socket = "", note = "command line only: it trims the output to the id, and a caller reading a field does not need it", toolType = "", socketType = "" )
    ] ),
  ( cli = "export", socket = "issue/export", mcp = "vissue_export", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "Option<String>", socketType = "Option<String>" )
    ] ),
  ( cli = "graph", socket = "issue/graph", mcp = "vissue_graph", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "Option<String>", socketType = "Option<String>" )
    ] ),
  ( cli = "hygiene", socket = "issue/hygiene", mcp = "vissue_hygiene", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "stale-days", tool = "stale_days", socket = "stale_days", note = "", toolType = "Option<i64>", socketType = "Option<i64>" )
    ] ),
  ( cli = "mirror", socket = "", mcp = "vissue_mirror", mutates = false, local = false,
    note = "no socket method: rendering writes a file, and a file the server writes lands on the server's disk rather than the caller's",
    fields = [
      ( cli = "project", tool = "projects", socket = "", note = "repeated on the command line, a list as a tool argument", toolType = "Option<Vec<String>>", socketType = "" ),
      ( cli = "format", tool = "format", socket = "", note = "", toolType = "Option<String>", socketType = "" ),
      ( cli = "state", tool = "state", socket = "", note = "", toolType = "Option<String>", socketType = "" ),
      ( cli = "check", tool = "", socket = "", note = "selects the freshness check, which is a separate operation with its own method", toolType = "", socketType = "" ),
      ( cli = "out", tool = "", socket = "", note = "command line only: it names a file to write, and a file the server writes lands on the wrong disk", toolType = "", socketType = "" )
    ] ),
  ( cli = "ping", socket = "events/ping", mcp = "vissue_ping", mutates = false, local = false,
    note = "appends to the event log, so two calls answer differently; it changes no issue, which is why it is not a mutating verb",
    fields = [
      ( cli = "detail", tool = "detail", socket = "detail", note = "", toolType = "Option<String>", socketType = "Option<String>" )
    ] ),
  ( cli = "roadmap", socket = "issue/roadmap", mcp = "vissue_roadmap", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "project", tool = "project", socket = "project", note = "", toolType = "Option<String>", socketType = "Option<String>" )
    ] ),
  ( cli = "wait", socket = "events/wait", mcp = "vissue_wait", mutates = false, local = false,
    note = "",
    fields = [
      ( cli = "id", tool = "id", socket = "id", note = "", toolType = "Option<String>", socketType = "Option<String>" ),
      ( cli = "last", tool = "last", socket = "last", note = "", toolType = "Option<u64>", socketType = "u64" , omittable = true ),
      ( cli = "poll-ms", tool = "poll_ms", socket = "poll_ms", note = "", toolType = "Option<u64>", socketType = "Option<u64>" ),
      ( cli = "timeout-ms", tool = "timeout_ms", socket = "timeout_ms", note = "", toolType = "Option<u64>", socketType = "Option<u64>" ),
      ( cli = "until-terminal", tool = "until_terminal", socket = "", note = "the method infers it from `id` being present", toolType = "Option<bool>", socketType = "" )
    ] ),
  ( cli = "waiting-on", socket = "issue/waiting_on", mcp = "vissue_waiting_on", mutates = false, local = false,
    note = "",
    fields = [] ),
  ( cli = "stale", socket = "issue/stale", mcp = "", mutates = false, local = false,
    note = "no tool: a stale sweep is a maintenance report rather than an agent action",
    fields = [
      ( cli = "days", tool = "", socket = "days", note = "no tool: the verb has none", toolType = "", socketType = "i64" ),
      ( cli = "project", tool = "", socket = "project", note = "no tool: the verb has none", toolType = "", socketType = "Option<String>" )
    ] ),
  ( cli = "bottlenecks", socket = "", mcp = "vissue_bottlenecks", mutates = false, local = false,
    note = "graph analytics report over open blockers; absent from the control socket, library callers use vissue_core::analytics::analyze_bottlenecks",
    fields = [
      ( cli = "project", tool = "project", socket = "", note = "narrows analysis to one project; absent from the control socket", toolType = "Option<String>", socketType = "" ),
      ( cli = "json", tool = "", socket = "", note = "command line only: the tool returns BottleneckReport JSON directly", toolType = "", socketType = "" )
    ] ),
  ( cli = "schedule", socket = "", mcp = "vissue_schedule", mutates = false, local = false,
    note = "wave and resource-conflict execution plan over open issues; absent from the control socket, library callers use vissue_core::schedule::plan_schedule",
    fields = [
      ( cli = "project", tool = "project", socket = "", note = "narrows scheduling to one project; absent from the control socket", toolType = "Option<String>", socketType = "" ),
      ( cli = "workers", tool = "workers", socket = "", note = "maximum concurrent worker shards per wave", toolType = "Option<usize>", socketType = "" ),
      ( cli = "no-group-subtrees", tool = "group_subtrees", socket = "", note = "command line disables grouping with a negated flag; tool takes an explicit boolean", toolType = "Option<bool>", socketType = "" ),
      ( cli = "unscoped", tool = "unscoped", socket = "", note = "policy for issues without scopes: warn, serialize, or project-lock", toolType = "Option<String>", socketType = "" ),
      ( cli = "no-fence-active", tool = "fence_active_claims", socket = "", note = "command line disables fencing with a negated flag; tool takes an explicit boolean", toolType = "Option<bool>", socketType = "" ),
      ( cli = "repo-scopes", tool = "repo_scopes", socket = "", note = "the repository a title names becomes the scope of an issue that declares none", toolType = "Option<bool>", socketType = "" ),
      ( cli = "repo-names", tool = "repo_names", socket = "", note = "names that are repositories even when one issue starts with them", toolType = "Option<Vec<String>>", socketType = "" ),
      ( cli = "json", tool = "", socket = "", note = "command line only: the tool returns ScheduleView JSON directly", toolType = "", socketType = "" )
    ] ),
  ( cli = "metrics", socket = "", mcp = "", mutates = false, local = false,
    note = "command line Kanban and Little's Law flow report over all visible routed projects; library callers use vissue_core::analytics::analyze_flow_now",
    fields = [
      ( cli = "project", tool = "", socket = "", note = "command line only: narrows flow metrics to one project", toolType = "", socketType = "" ),
      ( cli = "window", tool = "", socket = "", note = "command line only: rolling lookback window in days", toolType = "", socketType = "" ),
      ( cli = "json", tool = "", socket = "", note = "command line only: emits the FlowReport structure as JSON", toolType = "", socketType = "" )
    ] ),
  ( cli = "query", socket = "", mcp = "", mutates = false, local = false,
    note = "command line boolean query DSL over all visible routed projects; library callers use vissue_core::query::parse_query",
    fields = [
      ( cli = "project", tool = "", socket = "", note = "command line only: narrows query evaluation to one project", toolType = "", socketType = "" ),
      ( cli = "limit", tool = "", socket = "", note = "command line only: caps matching rows after sorting", toolType = "", socketType = "" ),
      ( cli = "json", tool = "", socket = "", note = "command line only: emits matching IssueRow array as JSON", toolType = "", socketType = "" )
    ] ),
  ( cli = "completions", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "bash", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "zsh", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "fish", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "elvish", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "powershell", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "man", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "merge-driver", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: git runs it on three versions of one file and it writes the merge into ours; it reads no corpus",
    fields = [] ),
  ( cli = "migrate-ledger", socket = "", mcp = "", mutates = false, local = true,
    note = "one-time local migration: copies each issues.org into append-only per-issue files and stops writing the project file. A remote caller has no checkout to split, so it is not a socket method.",
    fields = [
      ( cli = "dry-run", tool = "", socket = "", note = "report the split and write nothing", toolType = "", socketType = "" )
    ] ),
  ( cli = "keys", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "hud", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "tui", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "restart", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "status", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "stop", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "serve", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: it acts on this process rather than on the corpus",
    fields = [] ),
  ( cli = "init", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: initializes an in-repo tracker under .ljos/tickets (or --dir) with append-only ledger mode and optional age encryption recipients",
    fields = [] ),
  ( cli = "seal", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: converts a plaintext issue into append-only encrypted .srec chunks under issues/<id>.sealed/ using local recipient configuration",
    fields = [] ),
  ( cli = "unseal", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: decrypts an encrypted ticket back into a plaintext heading using a local age identity; attached secrets stay encrypted unless --drop-secrets is passed",
    fields = [] ),
  ( cli = "secret", socket = "", mcp = "", mutates = false, local = true,
    note = "local only: manages local age identities and append-only encrypted .srec secret chunks attached to issues (keygen, add, list, get, revoke, rekey, compact, verify)",
    fields = [] ),
  ( cli = "", socket = "", mcp = "vissue_org", mutates = false, local = false,
    note = "no subcommand of its own: the command line spells it `show --org`, and a tool cannot take a flag",
    fields = [] ),
  ( cli = "", socket = "issue/mirror_check", mcp = "vissue_mirror_check", mutates = false, local = false,
    note = "no subcommand of its own: the command line spells it `mirror --check PATH`, and a tool cannot take a flag",
    fields = [
      ( cli = "", tool = "path", socket = "path", note = "the file being judged; the command line passes it to --check", toolType = "String", socketType = "String" ),
      ( cli = "", tool = "projects", socket = "projects", note = "empty means the stamp's own list, since the file records what it covered", toolType = "Option<Vec<String>>", socketType = "Vec<String>", omittable = true )
    ] ),
];
