# What nfu asks about packages in one evaluation. Every answer comes through
# `tryEval`, so a package that throws does not fail the others. `tryEval` can't
# catch type errors: those fail the whole evaluation.
queries: pkgs:
let
  find = path: builtins.foldl' (set: name: set.${name} or (throw "nfu: no such attribute")) pkgs path;
  evaluates =
    path:
    let
      result = builtins.tryEval (builtins.isString ((find path).drvPath or null));
    in
    result.success && result.value;
  text =
    value:
    let
      result = builtins.tryEval value;
    in
    if result.success && builtins.isString result.value then result.value else "";
  drvPath = path: builtins.unsafeDiscardStringContext (find path).drvPath;
  inspect =
    { base, check }:
    if !evaluates base then
      { failed = "base"; }
    else if !evaluates check then
      { failed = "check"; }
    else
      {
        drvPath = drvPath base;
        checkDrvPath = drvPath check;
        version = text ((find base).version or "");
        # The markers that nfu.lib.mkOverlay leaves on what it replaces.
        nfuInput = text ((find base).passthru.nfuInput or "");
        nfuRevision = text ((find base).passthru.nfuRevision or "");
        nfuNarHash = text ((find base).passthru.nfuNarHash or "");
      };
in
map inspect queries
