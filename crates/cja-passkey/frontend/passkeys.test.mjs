import test from "node:test";
import assert from "node:assert/strict";
import {register, authenticate} from "./passkeys.mjs";

const bytes = Uint8Array.of(251,255);
const options = {mediation:"conditional", publicKey:{challenge:"-_8",allowCredentials:[{id:"AQ"}]}};
const base = {id:"id",type:"public-key",rawId:bytes.buffer};
const output = {...base,rawId:"-_8"};
const signal = new AbortController().signal;

function mock(t, credentials) {
  const original = Object.getOwnPropertyDescriptor(globalThis,"navigator");
  Object.defineProperty(globalThis,"navigator",{configurable:true,value:{credentials}});
  t.after(()=>original ? Object.defineProperty(globalThis,"navigator",original) : delete globalThis.navigator);
}

test("registration converts a copy and limits extensions",async t=>{
  const input={publicKey:{challenge:"-_8",user:{id:"Ag"},excludeCredentials:[{id:"Aw"}]}};
  const before=structuredClone(input);
  const response={clientDataJSON:bytes.buffer,attestationObject:Uint8Array.of(1).buffer,getTransports:()=>["usb"]};
  mock(t,{create(req){
    assert.equal(req.signal,signal);
    assert.deepEqual(req.publicKey,{challenge:bytes,user:{id:Uint8Array.of(2)},excludeCredentials:[{id:Uint8Array.of(3)}]});
    return {...base,response,getClientExtensionResults:()=>({credProps:{rk:false},other:true})};
  }});
  assert.deepEqual(await register(input,{signal}),{...output,response:{clientDataJSON:"-_8",attestationObject:"AQ",transports:["usb"]},clientExtensionResults:{credProps:{rk:false}}});
  delete response.getTransports;
  assert.deepEqual((await register(input,{signal})).response.transports,[]);
  assert.deepEqual(input,before);
});

test("conditional only by opt-in and nullable handle",async t=>{
  let conditional=false;
  mock(t,{get(req){
    assert.equal(req.signal,signal);
    assert.equal("mediation" in req,conditional);
    if(conditional) assert.equal(req.mediation,"conditional");
    assert.deepEqual(req.publicKey,{challenge:bytes,allowCredentials:[{id:Uint8Array.of(1)}]});
    return {...base,response:{clientDataJSON:bytes.buffer,authenticatorData:Uint8Array.of(2).buffer,signature:Uint8Array.of(3).buffer,userHandle:conditional?bytes.buffer:null}};
  }});
  assert.deepEqual(await authenticate(options,{signal}),{...output,response:{clientDataJSON:"-_8",authenticatorData:"Ag",signature:"Aw",userHandle:null},clientExtensionResults:{}});
  conditional=true;
  assert.equal((await authenticate(options,{signal,conditional})).response.userHandle,"-_8");
});

test("null, abort and missing API",async t=>{
  const api={get:()=>null,create:({signal})=>signal.throwIfAborted()};
  mock(t,api);
  await assert.rejects(authenticate(options),/No credential/);
  await assert.rejects(register(options,{signal:AbortSignal.abort()}),{name:"AbortError"});
  delete api.get;
  await assert.rejects(authenticate(options),/unavailable/);
});
