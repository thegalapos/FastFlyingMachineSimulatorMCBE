// Versioned .flyer editing I/O. Coordinates in the editor may be signed;
// serialization shifts them to the nonnegative, chunk-aligned disk frame.

const MAX_SAFE=BigInt(Number.MAX_SAFE_INTEGER);
const U64_MAX=(1n<<64n)-1n;
const coord=key=>key.split(',').map(Number);
const compare=(a,b)=>a[0]-b[0]||a[1]-b[1]||a[2]-b[2];
const compareEntities=(a,b)=>compare(a.position,b.position)||a.fuse-b.fuse||a.yOffset-b.yOffset||a.vy-b.vy||
  a.xOffset-b.xOffset||a.zOffset-b.zOffset||a.vx-b.vx||a.vz-b.vz;
const validMotion=({xOffset,yOffset,zOffset,vx,vy,vz})=>
  [xOffset,yOffset,zOffset].every(value=>value>=0&&value<1)&&[vx,vy,vz].every(value=>Math.abs(value)<=2);
const drifts=({xOffset,zOffset,vx,vy,vz})=>xOffset!==.5||zOffset!==.5||!!vx||!!vz||vy>0;
const safe=value=>{
  if(value>MAX_SAFE)throw Error('This flyer has coordinates or counts too large for browser editing.');
  return Number(value);
};

export function parseFlyer(raw){
  const bytes=raw instanceof Uint8Array?raw:new Uint8Array(raw);
  const view=new DataView(bytes.buffer,bytes.byteOffset,bytes.byteLength);
  let offset=0;
  const need=count=>{if(offset+count>bytes.length)throw Error('Truncated .flyer file');};
  const u8=()=>{need(1);return bytes[offset++];};
  const u16=()=>{need(2);const value=view.getUint16(offset,true);offset+=2;return value;};
  const f64=()=>{need(8);const value=view.getFloat64(offset,true);offset+=8;return value;};
  const varint=()=>{
    let value=0n;
    for(let i=0;i<10;i++){
      const byte=u8();value|=BigInt(byte&127)<<(7n*BigInt(i));
      if(!(byte&128)){
        if(value>U64_MAX)throw Error('Invalid .flyer integer');
        return safe(value);
      }
    }
    throw Error('Invalid .flyer integer');
  };
  const position=()=>[varint(),varint(),varint()];
  if(String.fromCharCode(u8(),u8(),u8(),u8())!=='FFLY')throw Error('Not a .flyer file');
  const version=u16();
  if(version<1||version>6)throw Error('Unsupported .flyer version');
  const phaseX=u8(),phaseZ=u8();
  need(8);const rngState=view.getBigUint64(offset,true);offset+=8;
  const pushLimit=varint();
  const cells=new Map();
  const sectionCount=varint();
  for(let i=0;i<sectionCount;i++){
    const cx=varint(),cz=varint(),sy=varint(),count=varint();
    for(let j=0;j<count;j++){
      const index=u16(),cell=u16();
      if(version===1&&(cell&15)>10)throw Error('Version-one flyer uses an unknown block kind');
      const x=cx*16+(index&15),y=sy*16+(index>>8),z=cz*16+((index>>4)&15);
      if(![x,y,z].every(Number.isSafeInteger))throw Error('This flyer has coordinates too large for browser editing.');
      cells.set(`${x},${y},${z}`,cell);
    }
  }
  const pistonLists=new Map();
  const listCount=varint();
  for(let i=0;i<listCount;i++){
    const owner=position().join(','),count=varint(),members=[];
    for(let j=0;j<count;j++)members.push(position().join(','));
    pistonLists.set(owner,members);
  }
  const containers=new Map(),primedTnt=[];
  if(version>=2){
    const capacities={11:320,12:1728,13:576},count=varint();let previous=null;
    for(let i=0;i<count;i++){
      const pos=position(),id=pos.join(','),tntCount=varint(),cooldown=u8(),powered=u8();
      const kind=(cells.get(id)||0)&15;
      if(previous&&compare(coord(previous),pos)>=0)throw Error('Invalid container ordering');
      if(!capacities[kind]||tntCount>capacities[kind]||cooldown>8||powered>1||
         (powered&&kind!==13)||
         (!tntCount&&!cooldown&&!powered))throw Error('Invalid container state');
      previous=id;containers.set(id,{tntCount,cooldown,powered:!!powered});
    }
    const entityCount=varint();let previousEntity=null;
    for(let i=0;i<entityCount;i++){
      const entity={position:position(),fuse:u8(),yOffset:version>=3?f64():0,vy:version>=3?f64():0,
        xOffset:version>=4?f64():.5,zOffset:version>=4?f64():.5,vx:version>=4?f64():0,vz:version>=4?f64():0};
      if(entity.fuse<1||entity.fuse>80||!validMotion(entity)||(version===3&&entity.vy>0)||
         (previousEntity&&compareEntities(previousEntity,entity)>0))
        throw Error('Invalid primed TNT entity');
      previousEntity={...entity};
      entity.fuse=Math.min(entity.fuse,40); // older writers used an 80-step fuse
      primedTnt.push(entity);
    }
  }
  if(offset!==bytes.length)throw Error('Unexpected trailing .flyer data');
  return {phaseX,phaseZ,rngState,pushLimit,cells,pistonLists,containers,primedTnt};
}

export function serializeFlyer(flyer){
  const positions=[...flyer.cells.keys(),...flyer.pistonLists.keys(),
    ...[...flyer.pistonLists.values()].flat(),...[...(flyer.containers||new Map()).keys()],
    ...(flyer.primedTnt||[]).map(entity=>entity.position.join(','))];
  const mins=[Infinity,Infinity,Infinity];
  for(const key of positions){const values=coord(key);for(let i=0;i<3;i++)mins[i]=Math.min(mins[i],values[i]);}
  if(!positions.length)mins.fill(0);
  const shift=[-Math.floor(mins[0]/16)*16,-mins[1],-Math.floor(mins[2]/16)*16];
  const moved=key=>coord(key).map((value,i)=>value+shift[i]);
  const sections=new Map();
  for(const [key,cell] of flyer.cells){
    const [x,y,z]=moved(key),section=[Math.floor(x/16),Math.floor(z/16),Math.floor(y/16)];
    if(section.some(value=>value<0))throw Error('Cannot normalize this flyer');
    const sectionKey=section.join(','),index=((y&15)<<8)|((z&15)<<4)|(x&15);
    if(!sections.has(sectionKey))sections.set(sectionKey,[]);
    sections.get(sectionKey).push([index,cell]);
  }
  const bytes=[];
  const u8=value=>bytes.push(value&255);
  const u16=value=>{u8(value);u8(value>>8);};
  const varint=value=>{
    let number=BigInt(value);
    if(number<0n||number>U64_MAX)throw Error('Coordinate exceeds .flyer format range');
    while(number>=128n){u8(Number((number&127n)|128n));number>>=7n;}
    u8(Number(number));
  };
  const position=values=>values.forEach(varint);
  const f64=value=>{
    const data=new DataView(new ArrayBuffer(8));data.setFloat64(0,value,true);
    for(let i=0;i<8;i++)u8(data.getUint8(i));
  };
  const drift=(flyer.primedTnt||[]).some(entity=>drifts({xOffset:.5,zOffset:.5,...entity}));
  // Cell bit 12 is a pending piston start.
  const starting=[...flyer.cells.values()].some(cell=>cell&4096);
  // Observer bits 9 and 10 are bedrock20 timing.
  const timed=[...flyer.cells.values()].some(cell=>(cell&15)===7&&cell&1536);
  const version=timed?6:starting?5:drift?4:(flyer.primedTnt||[]).some(entity=>entity.yOffset||entity.vy)?3:2;
  [...'FFLY'].forEach(char=>u8(char.charCodeAt(0)));
  u16(version);u8(flyer.phaseX);u8(flyer.phaseZ);
  for(let i=0;i<8;i++)u8(Number((flyer.rngState>>(8n*BigInt(i)))&255n));
  varint(flyer.pushLimit);
  const sortedSections=[...sections].sort((a,b)=>compare(coord(a[0]),coord(b[0])));
  varint(sortedSections.length);
  for(const [sectionKey,records] of sortedSections){
    position(coord(sectionKey));records.sort((a,b)=>a[0]-b[0]);varint(records.length);
    for(const [index,cell] of records){u16(index);u16(cell);}
  }
  const lists=[...flyer.pistonLists].filter(([,members])=>members.length)
    .sort((a,b)=>compare(moved(a[0]),moved(b[0])));
  varint(lists.length);
  for(const [owner,members] of lists){
    if(members.length>flyer.pushLimit)throw Error('Piston list exceeds push limit');
    position(moved(owner));varint(members.length);
    for(const member of members.map(moved).sort(compare))position(member);
  }
  const capacities={11:320,12:1728,13:576};
  const containers=[...(flyer.containers||new Map())].sort((a,b)=>compare(moved(a[0]),moved(b[0])));
  varint(containers.length);
  for(const [id,state] of containers){
    const kind=(flyer.cells.get(id)||0)&15;
    if(!capacities[kind]||!Number.isInteger(state.tntCount)||state.tntCount<0||
       state.tntCount>capacities[kind]||!Number.isInteger(state.cooldown)||
       state.cooldown<0||state.cooldown>8||typeof state.powered!=='boolean'||
       (state.powered&&kind!==13)||
       (!state.tntCount&&!state.cooldown&&!state.powered))
      throw Error('Invalid container state');
    position(moved(id));varint(state.tntCount);u8(state.cooldown);u8(Number(state.powered));
  }
  const entities=[...(flyer.primedTnt||[])].map(entity=>({position:moved(entity.position.join(',')),fuse:entity.fuse,
      yOffset:entity.yOffset||0,vy:entity.vy||0,xOffset:entity.xOffset??.5,zOffset:entity.zOffset??.5,
      vx:entity.vx||0,vz:entity.vz||0}))
    .sort(compareEntities);
  varint(entities.length);
  for(const entity of entities){
    if(!Number.isInteger(entity.fuse)||entity.fuse<1||entity.fuse>40)throw Error('Invalid primed TNT fuse');
    if(!validMotion(entity))throw Error('Invalid primed TNT offset or velocity');
    position(entity.position);u8(entity.fuse);
    if(version>=3){f64(entity.yOffset);f64(entity.vy);}
    if(version>=4){f64(entity.xOffset);f64(entity.zOffset);f64(entity.vx);f64(entity.vz);}
  }
  return {bytes:new Uint8Array(bytes),shift};
}

// A flyer in a link: a version, then deflated: the length of the notes (4 bytes), the notes as JSON (title, graph), the file. In base64 for URLs.
const LINK='1',LARGEST=1<<26; // LARGEST: bytes that a link may unpack to
async function through(bytes,stream){
  const reader=new Blob([bytes]).stream().pipeThrough(stream).getReader(),parts=[];let size=0;
  for(;;){
    const {done,value}=await reader.read();if(done)break;
    if((size+=value.length)>LARGEST){reader.cancel().catch(()=>{});throw Error('too large');}
    parts.push(value);
  }
  return new Uint8Array(await new Blob(parts).arrayBuffer());
}
export async function packLink(bytes,notes){
  const text=new TextEncoder().encode(JSON.stringify(notes)),all=new Uint8Array(4+text.length+bytes.length);
  new DataView(all.buffer).setUint32(0,text.length,true);all.set(text,4);all.set(bytes,4+text.length);
  let binary='';for(const byte of await through(all,new CompressionStream('deflate-raw')))binary+=String.fromCharCode(byte);
  return LINK+btoa(binary).replace(/\+/g,'-').replace(/\//g,'_').replace(/=+$/,'');
}
/** {bytes, notes}. Throws a message for the user if it is no such link, or not all of it. */
export async function unpackLink(text){
  try{
    if(text[0]!==LINK)throw Error('version');
    const packed=Uint8Array.from(atob(text.slice(1).replace(/-/g,'+').replace(/_/g,'/')),char=>char.charCodeAt(0));
    const all=await through(packed,new DecompressionStream('deflate-raw')),size=new DataView(all.buffer).getUint32(0,true);
    if(4+size>all.length)throw Error('short');
    const notes=JSON.parse(new TextDecoder().decode(all.subarray(4,4+size))),bytes=all.slice(4+size);
    parseFlyer(bytes);
    return {bytes,notes:notes&&typeof notes==='object'?notes:{}};
  }catch{throw Error('This link is damaged: part of it may be missing');}
}
