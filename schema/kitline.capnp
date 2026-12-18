@0xd7b3a91e4c62f805;

enum TrackSource {
  none @0;
  changeId @1;
  patchId @2;
}

struct StampResult {
  id @0 :Text;
  message @1 :Text;
  added @2 :Bool;
}

struct TrackResult {
  rev @0 :Text;
  commitSha @1 :Text;
  id @2 :Text;
  source @3 :TrackSource;
  found @4 :Bool;
}

struct KitSummary {
  deed @0 :Text;
  base @1 :Text;
  tip @2 :Text;
  rev @3 :Text;
  stored @4 :Bool;
  dir @5 :Text;
}

enum TriageBucket {
  keep @0;
  drop @1;
  rebase @2;
  rest @3;
  unsorted @4;
}

struct TriageRow {
  branch @0 :Data;
  sha @1 :Text;
  base @2 :Text;
  ahead @3 :UInt64;
  behind @4 :UInt64;
  authorOld @5 :Text;
  authorNew @6 :Text;
  authorNewEpoch @7 :Int64;
  grade @8 :Text;
  bucket @9 :TriageBucket;
  check @10 :Text;
  evidence @11 :Text;
  applies @12 :Text;
  conflicts @13 :Text;
  dropped @14 :Text;
  reason @15 :Text;
  builds @16 :Text;
}

struct TriagePlan {
  repo @0 :Text;
  trunk @1 :Text;
  remote @2 :Text;
  trunkSha @3 :Text;
  include @4 :List(Text);
  exclude @5 :List(Text);
  snapshot @6 :Text;
  version @7 :Text;
  rows @8 :List(TriageRow);
  stacks @9 :UInt64;
  orderCount @10 :UInt64;
  runsCount @11 :UInt64;
  orderLines @12 :List(Text);
}

struct PlanNode {
  id @0 :Text;
  kind @1 :Text;
  repo @2 :Text;
  branch @3 :Text;
  baseRef @4 :Text;
  baseSha @5 :Text;
  headSha @6 :Text;
  lease @7 :Text;
  leaseMatch @8 :Text;
  tree @9 :Text;
  claimedTree @10 :Text;
  ahead @11 :Text;
  behind @12 :Text;
  mergeTree @13 :Text;
  mergeFiles @14 :Text;
  pr @15 :Text;
  prState @16 :Text;
  basePr @17 :Text;
  basePrState @18 :Text;
  supersededBy @19 :Text;
  supersedes @20 :Text;
  landed @21 :Text;
  refused @22 :List(Text);
  notes @23 :List(Text);
  merge @24 :Text;
  private @25 :Bool;
  keepHead @26 :List(Text);
}

struct PlanEdge {
  from @0 :Text;
  to @1 :Text;
  kind @2 :Text;
}

struct PlanPin {
  consumer @0 :Text;
  file @1 :Text;
  line @2 :UInt64;
  spec @3 :Text;
  dep @4 :Text;
  note @5 :Text;
  private @6 :Bool;
}

struct PlanBlock {
  id @0 :Text;
  lines @1 :List(Text);
}

struct PlanReport {
  exitCode @0 :Int32;
  reasons @1 :List(Text);
  nodes @2 :List(PlanNode);
  edges @3 :List(PlanEdge);
  pins @4 :List(PlanPin);
  notes @5 :List(Text);
  batches @6 :List(Text);
  blocks @7 :List(PlanBlock);
  ci @8 :Text;
  manuals @9 :List(Text);
  script @10 :Text;
  writeScript @11 :Bool;
}

enum LandVerdict {
  landed @0;
  notUseful @1;
  unresolved @2;
  testFailed @3;
  commitFailed @4;
  pushFailed @5;
}

struct LandRow {
  branch @0 :Text;
  verdict @1 :LandVerdict;
  commitSha @2 :Text;
  detail @3 :Text;
}

struct LandReport {
  repo @0 :Text;
  trunk @1 :Text;
  remote @2 :Text;
  trunkBefore @3 :Text;
  trunkAfter @4 :Text;
  rows @5 :List(LandRow);
}
