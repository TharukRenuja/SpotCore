const assert = require('node:assert/strict');
const vm = require('node:vm');
const fs = require('node:fs');
const path = require('node:path');
const source = fs.readFileSync(path.join(__dirname, '../../resources/player-bridge.js'), 'utf8');
const messages = [], listeners = {}, calls = [];
const state = { item: {uri:'spotify:ad:id', title:'Ad', type:'ad'}, restrictions:{canSeek:false}, isPaused:false };
const media = {aac: true, drm: true};
const services = {
  ShuffleAPI: {
    getAvailableShuffleModes: async uri => uri === 'spotify:playlist:test' ? [0, 1, 2] : [0, 1],
    setShuffle: async (uri, mode) => { calls.push({uri, mode}); state.shuffle = mode !== 0; state.smartShuffle = mode === 2; },
  },
  PlayerAPI: {
    getState: () => state,
    getQueue: () => ({current:state.item, queued:[], nextUp:[]}),
    getEvents: () => ({addListener:(name, fn) => { listeners[name] = fn; }}),
    pause: async () => {calls.push('pause');},
  },
  PlayerSDK: {harmony: {
    setName: async name => {calls.push('name:' + name); return true;},
    _streamer: {
    setMediaPlaybackQuality: async quality => {calls.push('quality:' + quality.audio); return true;},
    _playerPromise: Promise.resolve({
      _currentContent: {_bitrate: 256000, _mimeType: 'audio/aac'},
      _preferredMediaPlaybackQuality: {audio: 'very_high'},
    }),
  }}},
  PlaybackAPI: {getVolume:()=>0.5, setVolume:async n=>calls.push(n)},
  LibraryAPI: {contains:async (...uris)=>uris.map(()=>true)},
  TokenProvider: {getToken:async()=>({accessToken:'secret',accessTokenExpirationTimestampMs:123,clientId:'client'})},
};
const registry = new Map(Object.keys(services).map(name=>[Symbol(name), services[name]]));
let graphqlResult = null;
const platform = {version:'test', getRegistry:()=>({_map:registry, resolve:key=>registry.get(key)}),
  getGraphQLLoader:()=>async (def, variables)=>graphqlResult || ({data:{name:def.name, variables,track:{_uri:'spotify:track:test',data:{__typename:'Track',name:'Saved'}},_private:'hidden'}})};
const host = {querySelectorAll:()=>[], '__reactContainer$test':{memoizedProps:{value:platform}}};
const context = vm.createContext({location:{origin:'https://open.spotify.com'},
  document:{getElementById:()=>host, createElement:()=>({canPlayType:()=>media.aac ? "probably" : ""})},
  navigator:{requestMediaKeySystemAccess:async()=>{if(!media.drm)throw new Error("CDM incompatible");return {}; }}, window:{__mspHostPost:json=>messages.push(JSON.parse(json))},
  setTimeout:()=>{throw Error('Unexpected service lookup retry');}, console});
vm.runInContext(source, context);
(async () => {
  const bridge = context.window.Myspoti;
  assert.equal(messages[0].type, 'ready');
  assert.equal(messages[1].state.track.kind, 'ad');
  assert.equal(messages[1].state.restrictions.canSeek, false);
  await bridge.call(null, 'player.pause', {});
  assert.equal(calls[0], 'pause');
  assert.equal(await bridge.call(null, 'player.setAudioQuality', {level:'very_high'}), true);
  assert.equal(calls[1], 'quality:very_high');
  const streamer = services.PlayerSDK.harmony._streamer;
  const setQuality = streamer.setMediaPlaybackQuality;
  streamer.setMediaPlaybackQuality = async () => false;
  await assert.rejects(bridge.call(null, 'player.setAudioQuality', {level:'high'}), /rejected/);
  streamer.setMediaPlaybackQuality = setQuality;
  const info = await bridge.call(null, 'player.audioInfo', {});
  assert.equal(info.bitrate, 256000);
  assert.equal(info.mime, 'audio/aac');
  assert.equal(info.level, 'very_high');
  assert.equal(info.sampleRateHz, null);
  const content = (await streamer._playerPromise)._currentContent;
  const box = (type, payload) => {
    const result = Buffer.alloc(8 + payload.length);
    result.writeUInt32BE(result.length); result.write(type, 4); payload.copy(result, 8);
    return result;
  };
  for (const type of ['mp4a', 'enca']) {
    for (const rate of [44100, 48000]) {
      const entry = Buffer.alloc(28); entry.writeUInt32BE(rate * 65536, 24);
      const entries = Buffer.alloc(8); entries.writeUInt32BE(1, 4);
      const init = box('moov', box('stsd', Buffer.concat([entries, box(type, entry)])));
      content._initSegment = {bufferSet: {audio: {buffer: init}}};
      assert.equal((await bridge.call(null, 'player.audioInfo', {})).sampleRateHz, rate);
      content._initSegment.bufferSet.audio.buffer = init.subarray(0, init.length - 1);
      assert.equal((await bridge.call(null, 'player.audioInfo', {})).sampleRateHz, null);
    }
  }
  for (const buffer of [null, Buffer.alloc(0), Buffer.from([0,0,0,1,109,111,111,118])]) {
    content._initSegment = {bufferSet: {audio: {buffer}}};
    assert.equal((await bridge.call(null, 'player.audioInfo', {})).sampleRateHz, null);
  }
  delete content._initSegment;

  assert.equal(await bridge.call(null, 'player.setDeviceName', {name:'SpotCore'}), true);
  assert.equal(calls.at(-1), 'name:SpotCore');
  state.context = {uri:'spotify:playlist:test'};
  await bridge.call(null, 'player.state', {});
  await new Promise(setImmediate);
  let shuffleState = await bridge.call(null, 'player.state', {});
  assert.deepEqual(Array.from(shuffleState.availableShuffleModes), [0, 1, 2]);
  assert.equal(shuffleState.smartShuffle, false);
  await bridge.call(null, 'player.setShuffleMode', {mode:2});
  assert.deepEqual(calls.at(-1), {uri:'spotify:playlist:test', mode:2});
  assert.equal((await bridge.call(null, 'player.state', {})).smartShuffle, true);
  await bridge.call(null, 'player.setShuffleMode', {mode:1});
  assert.equal(calls.at(-1).mode, 1);
  await bridge.call(null, 'player.setShuffleMode', {mode:0});
  assert.equal(calls.at(-1).mode, 0);
  state.context = {uri:'spotify:playlist:restricted'};
  await bridge.call(null, 'player.state', {});
  await new Promise(setImmediate);
  shuffleState = await bridge.call(null, 'player.state', {});
  assert.deepEqual(Array.from(shuffleState.availableShuffleModes), [0, 1]);
  assert.equal(shuffleState.smartShuffle, false);
  const shuffleCallCount = calls.length;
  await assert.rejects(bridge.call(null, 'player.setShuffleMode', {mode:2}), /unavailable/);
  assert.equal(calls.length, shuffleCallCount);
  const getModes = services.ShuffleAPI.getAvailableShuffleModes;
  let finishModes;
  services.ShuffleAPI.getAvailableShuffleModes = () => new Promise(resolve => { finishModes = resolve; });
  state.context = {uri:'spotify:playlist:slow'};
  const immediateState = await Promise.race([
    bridge.call(null, 'player.state', {}),
    new Promise(resolve => setImmediate(() => resolve('blocked-on-shuffle'))),
  ]);
  assert.notEqual(immediateState, 'blocked-on-shuffle', 'state must not wait for shuffle discovery');
  assert.equal(immediateState.contextUri, 'spotify:playlist:slow');
  assert.equal(immediateState.availableShuffleModes, null);
  assert.equal(typeof finishModes, 'function');
  state.context = {uri:'spotify:playlist:test'};
  finishModes([0, 1]);
  await new Promise(setImmediate);
  services.ShuffleAPI.getAvailableShuffleModes = getModes;
  await bridge.call(null, 'player.state', {});
  await new Promise(setImmediate);
  assert.deepEqual(Array.from((await bridge.call(null, 'player.state', {})).availableShuffleModes), [0, 1, 2]);
  state.context = null;
  await assert.rejects(bridge.call(null, 'player.setShuffleMode', {mode:2}), /context/);
  let drm = await bridge.call(null, 'player.drmSupport', {});
  assert.equal(drm.widevine, true);
  assert.equal(drm.aac, true);
  media.drm = false;
  drm = await bridge.call(null, 'player.drmSupport', {});
  assert.equal(drm.widevine, false);
  assert.match(drm.error, /incompatible/);
  media.drm = true; media.aac = false;
  assert.equal((await bridge.call(null, 'player.drmSupport', {})).aac, false);
  media.aac = true;
  const result = await bridge.call(null, 'gql.query', {name:'getTrack',hash:'a',variables:{uri:'spotify:track:id'}});
  assert.equal(result.data.name, 'getTrack');
  assert.equal(result.data.track._uri, 'spotify:track:test');
  assert.equal(result.data.track.data.__typename, 'Track');
  assert.equal(result.data._private, undefined);
  assert.equal(result.data.variables.uri, 'spotify:track:id');
  const sharedArt = {sources:[{url:'https://example.com/art',width:300}]};
  const sharedTitle = {transformedLabel:'Music'};
  const browseCard = uri => ({uri,content:{data:{data:{cardRepresentation:{title:sharedTitle,artwork:sharedArt}}}}});
  graphqlResult = {data:{browseStart:{sections:{items:[{sectionItems:{items:[
    browseCard('spotify:page:music'),browseCard('spotify:page:podcasts')
  ]}}]}}}};
  const browse = await bridge.call(null, 'gql.query', {name:'browseAll',hash:'a'});
  const cards = browse.data.browseStart.sections.items[0].sectionItems.items;
  for (const card of cards) {
    assert.equal(card.content.data.data.cardRepresentation.title.transformedLabel,'Music');
    assert.equal(card.content.data.data.cardRepresentation.artwork.sources[0].url,'https://example.com/art');
  }
  const cycle = {name:'kept'}; cycle.self = cycle;
  graphqlResult = {data:{first:cycle,second:cycle}};
  const cyclic = await bridge.call(null, 'gql.query', {name:'home',hash:'a'});
  assert.equal(cyclic.data.first.name,'kept');
  assert.equal(cyclic.data.second.name,'kept');
  assert.equal(cyclic.data.first.self,null);
  assert.equal(cyclic.data.second.self,null);
  let deep = {name:'leaf'};
  for(let i=0;i<100;i++)deep={child:deep};
  graphqlResult = {data:deep};
  const bounded = await bridge.call(null, 'gql.query', {name:'home',hash:'a'});
  let branch=bounded.data,levels=0;
  while(branch){branch=branch.child;levels++;}
  assert.ok(levels<=65,'unbounded serialization depth');
  graphqlResult = {data:Array.from({length:100005},()=>({title:'bounded'}))};
  const wide = await bridge.call(null, 'gql.query', {name:'home',hash:'a'});
  assert.equal(wide.data[0].title,'bounded');
  assert.equal(wide.data.at(-1),null,'unbounded object traversal');
  graphqlResult = null;
  const token = await bridge.call(null, 'token.get', {});
  assert.equal(token.accessToken, 'secret');
  assert.equal(token.appVersion, 'test');
  await assert.rejects(bridge.call(null, 'service.call', {service:'PlayerAPI',method:'_private'}));
  await assert.rejects(bridge.call(null, 'unknown', {}));
  vm.runInContext('Date.now = () => 5000', context);
  Object.assign(state, {positionAsOfTimestamp:1000, timestamp:1000, duration:10000, speed:1.5, isPaused:false, isBuffering:false});
  let live = await bridge.call(null, 'player.state', {});
  assert.equal(live.positionMs, 7000);
  assert.equal(live.timestamp, 5000);
  state.duration = 4000;
  assert.equal((await bridge.call(null, 'player.state', {})).positionMs, 4000);
  state.duration = 10000;
  state.isPaused = true;
  assert.equal((await bridge.call(null, 'player.state', {})).positionMs, 1000);
  state.isPaused = false; state.isBuffering = true;
  assert.equal((await bridge.call(null, 'player.state', {})).positionMs, 1000);
  state.isBuffering = false; state.timestamp = 6000;
  assert.equal((await bridge.call(null, 'player.state', {})).positionMs, 1000);
  delete state.timestamp;
  assert.equal((await bridge.call(null, 'player.state', {})).positionMs, 1000);
  listeners.update();
  assert.equal(messages.at(-1).type, 'state');
  const count = messages.length;
  vm.runInContext(source, context);
  assert.equal(messages.length, count + 3);
  assert.throws(()=>vm.runInNewContext(source, {location:{origin:'https://example.com'}}), /Spotify origin/);
  console.log('bridge runtime checks passed');
})().catch(error=>{console.error(error); process.exitCode=1;});

// Service-discovery failures must describe the failed stage, not assert a bad login.
{
  let now = 0;
  let retry;
  const output = [];
  const broken = vm.createContext({
    location: {origin: 'https://open.spotify.com'},
    document: {getElementById: () => ({querySelectorAll: () => []})},
    window: {__mspHostPost: json => output.push(JSON.parse(json))},
    Date: {now: () => now}, setTimeout: fn => { retry = fn; },
  });
  vm.runInContext(source, broken);
  now = 60001;
  retry();
  assert.match(output[0].error, /platform or PlayerAPI is not ready/);
  assert.doesNotMatch(output[0].error, /log in to Spotify Web Player/);
}
