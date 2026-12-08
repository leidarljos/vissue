@0xd74f9e2b11a5c309;

# Binary Cap'n Proto wire protocol for vissue control socket RPC and HUD summon.

struct RpcId {
  union {
    none @0 :Void;
    nullVal @1 :Void;
    number @2 :Int64;
    text @3 :Text;
  }
}

struct RpcError {
  code @0 :Int32;
  message @1 :Text;
  hasData @2 :Bool;
  dataJson @3 :Text;
}

struct RpcRequest {
  id @0 :RpcId;
  method @1 :Text;
  hasParams @2 :Bool;
  paramsJson @3 :Text;
}

struct RpcResponse {
  id @0 :RpcId;
  union {
    resultJson @1 :Text;
    error @2 :RpcError;
    empty @3 :Void;
  }
}

struct RpcNotification {
  method @0 :Text;
  hasParams @1 :Bool;
  paramsJson @2 :Text;
}

struct RpcEnvelope {
  union {
    request @0 :RpcRequest;
    response @1 :RpcResponse;
    notification @2 :RpcNotification;
  }
}

enum SummonAction {
  show @0;
  hide @1;
  toggle @2;
}

struct SummonRequest {
  action @0 :SummonAction;
  hasToken @1 :Bool;
  token @2 :Text;
}
