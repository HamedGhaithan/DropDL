import {useCallback,useEffect,useRef,useState} from 'react'
import {API_BASE,request} from './api'
import {Language} from './i18n'
import {clipClock} from './ClipTimeInput'

// Live clip preview: the video plays straight from the site while you pick the cut. Nothing is downloaded
// until you export the clip, and then only the selected part is fetched.

type Controller={time:()=>number;duration:()=>number;paused:()=>boolean;play:()=>void;pause:()=>void;seek:(t:number)=>void}
type YTPlayer={getCurrentTime():number;getDuration():number;getPlayerState():number;playVideo():void;pauseVideo():void;seekTo(t:number,ahead:boolean):void;destroy():void}

export function youtubeId(value:string):string|null{
 try{
  const u=new URL(value.trim());const host=u.hostname.replace(/^(www|m|music)\./,'')
  if(host==='youtu.be')return u.pathname.slice(1).split('/')[0]||null
  if(host==='youtube.com'||host==='youtube-nocookie.com'){
   if(u.pathname==='/watch')return u.searchParams.get('v')
   const m=u.pathname.match(/^\/(shorts|live|embed|v)\/([\w-]{6,})/);if(m)return m[2]
  }
 }catch{}
 return null
}

let youtubeApi:Promise<any>|null=null
function loadYouTube(){
 if(youtubeApi)return youtubeApi
 youtubeApi=new Promise((resolve,reject)=>{
  const w=window as any
  if(w.YT?.Player)return resolve(w.YT)
  const previous=w.onYouTubeIframeAPIReady
  w.onYouTubeIframeAPIReady=()=>{previous?.();resolve(w.YT)}
  const script=document.createElement('script');script.src='https://www.youtube.com/iframe_api';script.async=true
  script.onerror=()=>{youtubeApi=null;reject(new Error('The YouTube player could not load. Check your connection.'))}
  document.head.appendChild(script)
 })
 return youtubeApi
}

type Props={url:string;lang:Language;start:number;end:number;setStart:(v:number)=>void;setEnd:(v:number)=>void;knownDuration?:number;onDuration:(d:number)=>void;onFallback:()=>void;fallbackDisabled?:boolean}

export default function LivePreview({url,lang,start,end,setStart,setEnd,knownDuration,onDuration,onFallback,fallbackDisabled}:Props){
 const text=(en:string,ar:string)=>lang==='ar'?ar:en
 const yt=youtubeId(url)
 const [kind,setKind]=useState<'youtube'|'stream'>(yt?'youtube':'stream')
 const [stream,setStream]=useState<string|null>(null)
 const [status,setStatus]=useState<'loading'|'ready'|'error'>('loading')
 const [error,setError]=useState('')
 const [position,setPosition]=useState(0)
 const [duration,setDuration]=useState(knownDuration||0)
 const [playing,setPlaying]=useState(false)
 const [selectionOnly,setSelectionOnly]=useState(false)
 const [loop,setLoop]=useState(true)
 const [zoom,setZoom]=useState(false)
 const [hover,setHover]=useState<number|null>(null)
 const ctl=useRef<Controller|null>(null)
 const video=useRef<HTMLVideoElement>(null)
 const ytHost=useRef<HTMLDivElement>(null)
 const track=useRef<HTMLDivElement>(null)
 const range=useRef({start,end,selectionOnly,loop});range.current={start,end,selectionOnly,loop}
 const drag=useRef<{what:'start'|'end'|'move'|'head';offset:number;length:number}|null>(null)

 const learnDuration=useCallback((d:number)=>{if(!Number.isFinite(d)||d<=0)return;setDuration(d);onDuration(d)
  const r=range.current   // keep the cut inside the video
  if(r.end>d||r.start>=d){const a=r.start>=d?0:r.start;setStart(a);setEnd(d)}},[onDuration,setStart,setEnd])

 // YouTube plays in its own embedded player; everything else is relayed by the engine.
 useEffect(()=>{
  if(kind!=='youtube'||!yt)return
  let player:YTPlayer|null=null,cancelled=false
  setStatus('loading');setError('')
  loadYouTube().then(YT=>{
   if(cancelled||!ytHost.current)return
   const mount=document.createElement('div');ytHost.current.replaceChildren(mount)
   player=new YT.Player(mount,{videoId:yt,width:'100%',height:'100%',
    playerVars:{controls:0,rel:0,playsinline:1,disablekb:1,iv_load_policy:3,fs:0,origin:window.location.origin},
    events:{
     onReady:()=>{if(cancelled||!player)return;const p=player
      ctl.current={time:()=>p.getCurrentTime()||0,duration:()=>p.getDuration()||0,paused:()=>p.getPlayerState()!==1,play:()=>p.playVideo(),pause:()=>p.pauseVideo(),seek:t=>p.seekTo(t,true)}
      learnDuration(p.getDuration());if(range.current.start>0){p.seekTo(range.current.start,true);p.pauseVideo()}setStatus('ready')},
     onStateChange:(e:{data:number})=>{setPlaying(e.data===1);if(e.data===1&&player)learnDuration(player.getDuration())},
     onError:()=>{if(!cancelled){ctl.current=null;setKind('stream')}}   // embedding is off for this video: use the relay
    }})
  }).catch(e=>{if(!cancelled){setKind('stream')}void e})
  return()=>{cancelled=true;ctl.current=null;try{player?.destroy()}catch{}}
 },[kind,yt])

 useEffect(()=>{
  if(kind!=='stream')return
  let cancelled=false
  setStatus('loading');setError('');setStream(null)
  request<{stream:string;duration?:number}>('/api/stream',{url:url.trim()},120000).then(r=>{
   if(cancelled)return
   if(r.duration)learnDuration(r.duration)
   setStream(API_BASE+r.stream)
  }).catch(e=>{if(!cancelled){setStatus('error');setError(e instanceof Error?e.message:String(e))}})
  return()=>{cancelled=true}
 },[kind,url])

 const attachVideo=()=>{
  const v=video.current;if(!v)return
  ctl.current={time:()=>v.currentTime,duration:()=>v.duration,paused:()=>v.paused,play:()=>{void v.play().catch(()=>{})},pause:()=>v.pause(),seek:t=>{v.currentTime=t}}
  learnDuration(v.duration);v.currentTime=Math.min(range.current.start,Number.isFinite(v.duration)?v.duration:range.current.start);setStatus('ready')
 }

 // One clock: follow the playhead and keep "play selection" inside the cut.
 useEffect(()=>{
  const id=window.setInterval(()=>{
   const c=ctl.current;if(!c)return
   const t=c.time();setPosition(t)
   const r=range.current
   if(r.selectionOnly&&!c.paused()&&t>=r.end-0.02){if(r.loop)c.seek(r.start);else{c.pause();c.seek(r.end);setSelectionOnly(false)}}
  },40)
  return()=>window.clearInterval(id)
 },[])

 // Moving a cut point while paused shows that exact moment.
 const lastStart=useRef(start),lastEnd=useRef(end)
 useEffect(()=>{const c=ctl.current;if(c&&c.paused()&&Math.abs(lastStart.current-start)>.001&&!drag.current)c.seek(start);lastStart.current=start},[start])
 useEffect(()=>{const c=ctl.current;if(c&&c.paused()&&Math.abs(lastEnd.current-end)>.001&&!drag.current)c.seek(Math.max(start,end-.05));lastEnd.current=end},[end])

 const total=duration||knownDuration||Math.max(end+10,60)
 const pad=Math.max(2,(end-start)*.25)
 const view=zoom?{a:Math.max(0,start-pad),b:Math.min(total,end+pad)}:{a:0,b:total}
 const span=Math.max(.001,view.b-view.a)
 const pct=(t:number)=>`${Math.min(100,Math.max(0,(t-view.a)/span*100))}%`
 const timeAt=(clientX:number)=>{const r=track.current!.getBoundingClientRect();return Math.min(total,Math.max(0,view.a+(clientX-r.left)/r.width*span))}

 const seek=(t:number)=>{const c=ctl.current;if(!c)return;const v=Math.min(total,Math.max(0,t));c.seek(v);setPosition(v)}
 const toggle=()=>{const c=ctl.current;if(!c)return;if(c.paused()){setSelectionOnly(false);c.play()}else{c.pause();setSelectionOnly(false)}}
 const playSelection=()=>{const c=ctl.current;if(!c||end<=start)return;setSelectionOnly(true);c.seek(start);c.play()}
 const markStart=()=>{const t=ctl.current?.time()??position;setStart(Math.min(t,Math.max(0,end-.1)))}
 const markEnd=()=>{const t=ctl.current?.time()??position;setEnd(Math.max(t,start+.1))}
 const nudge=(which:'start'|'end',by:number)=>which==='start'?setStart(Math.min(Math.max(0,start+by),end-.1)):setEnd(Math.min(total,Math.max(end+by,start+.1)))

 const down=(what:'start'|'end'|'move'|'head')=>(e:React.PointerEvent)=>{
  e.stopPropagation();e.preventDefault();(e.currentTarget as HTMLElement).setPointerCapture(e.pointerId)
  const t=timeAt(e.clientX)
  drag.current={what,offset:t-start,length:end-start}
  if(what==='head'){ctl.current?.pause();setSelectionOnly(false);seek(t)}
 }
 const move=(e:React.PointerEvent)=>{
  const t=timeAt(e.clientX);setHover(t)
  const d=drag.current;if(!d)return
  if(d.what==='head')seek(t)
  else if(d.what==='start'){const v=Math.min(t,end-.1);setStart(v);ctl.current?.seek(v)}
  else if(d.what==='end'){const v=Math.max(t,start+.1);setEnd(v);ctl.current?.seek(Math.max(start,v-.05))}
  else{const a=Math.min(Math.max(0,t-d.offset),total-d.length);setStart(a);setEnd(a+d.length);ctl.current?.seek(a)}
 }
 const up=()=>{drag.current=null}

 const keys=(e:React.KeyboardEvent)=>{
  const target=e.target as HTMLElement;if(target.closest('input,textarea,select'))return
  const step=e.shiftKey?5:1
  const map:Record<string,()=>void>={' ':toggle,k:toggle,i:markStart,o:markEnd,p:playSelection,l:()=>setLoop(v=>!v),z:()=>setZoom(v=>!v),
   arrowleft:()=>seek(position-step),arrowright:()=>seek(position+step),j:()=>seek(position-5),home:()=>seek(start),end:()=>seek(end),',':()=>seek(position-1/30),'.':()=>seek(position+1/30)}
  const run=map[e.key.toLowerCase()];if(run){e.preventDefault();run()}
 }

 const ticks=Array.from({length:7},(_,i)=>view.a+span*i/6)
 const ready=status==='ready'

 return <div className="live-preview" tabIndex={0} onKeyDown={keys} aria-label={text('Live clip preview','معاينة مباشرة للمقطع')}>
  <div className="lp-stage">
   {kind==='youtube'?<div className="lp-embed" ref={ytHost}/>:stream&&<video ref={video} src={stream} playsInline preload="auto" onLoadedMetadata={attachVideo} onClick={toggle}
     onPlay={()=>setPlaying(true)} onPause={()=>setPlaying(false)} onError={()=>{setStatus('error');setError(text('This video cannot be played live here.','لا يمكن تشغيل هذا الفيديو مباشرة هنا.'))}}/>}
   {status==='loading'&&<div className="lp-overlay"><span className="lp-spinner"/><span>{text('Opening a live preview… nothing is downloaded','جارٍ فتح معاينة مباشرة… لن يتم تنزيل أي شيء')}</span></div>}
   {status==='error'&&<div className="lp-overlay lp-error"><strong>{text('Live preview is not available for this link','المعاينة المباشرة غير متاحة لهذا الرابط')}</strong><span>{error}</span>
    <button className="primary compact" disabled={fallbackDisabled} onClick={onFallback}>{text('Download a preview instead','تنزيل معاينة بدلاً من ذلك')}</button></div>}
   <span className="lp-badge">{text('LIVE · not downloaded','مباشر · غير مُنزَّل')}</span>
  </div>

  <div className="lp-bar">
   <button className="lp-play" disabled={!ready} onClick={toggle} aria-label={playing?text('Pause','إيقاف مؤقت'):text('Play','تشغيل')}>{playing?<svg viewBox="0 0 24 24" width="18" height="18"><rect x="6" y="5" width="4" height="14" rx="1" fill="currentColor"/><rect x="14" y="5" width="4" height="14" rx="1" fill="currentColor"/></svg>:<svg viewBox="0 0 24 24" width="18" height="18"><path d="M8 5.5v13l11-6.5z" fill="currentColor"/></svg>}</button>
   <span className="lp-time" dir="ltr">{clipClock(position)} <span>/ {clipClock(total)}</span></span>
   <button className="secondary compact" disabled={!ready} onClick={()=>seek(position-5)} title="J">−5s</button>
   <button className="secondary compact" disabled={!ready} onClick={()=>seek(position+5)}>+5s</button>
   <span className="lp-spacer"/>
   <button className="primary compact" disabled={!ready||end<=start} onClick={playSelection} title="P">{text('Play selection','تشغيل التحديد')}</button>
   <label className="toggle lp-toggle"><input type="checkbox" checked={loop} onChange={e=>setLoop(e.target.checked)}/>{text('Loop','تكرار')}</label>
   <label className="toggle lp-toggle"><input type="checkbox" checked={zoom} onChange={e=>setZoom(e.target.checked)}/>{text('Zoom to cut','تكبير على المقطع')}</label>
  </div>

  <div className="lp-track-wrap" dir="ltr">
   <div className="lp-track" ref={track} onPointerDown={ready?down('head'):undefined} onPointerMove={move} onPointerUp={up} onPointerCancel={up} onPointerLeave={()=>{if(!drag.current)setHover(null)}}>
    <div className="lp-dim" style={{left:0,width:pct(start)}}/>
    <div className="lp-dim" style={{left:pct(end),right:0}}/>
    <div className="lp-sel" style={{left:pct(start),width:`calc(${pct(end)} - ${pct(start)})`}} onPointerDown={ready?down('move'):undefined}>
     <span className="lp-sel-len">{clipClock(Math.max(0,end-start))}</span>
    </div>
    <div className="lp-handle start" style={{left:pct(start)}} onPointerDown={ready?down('start'):undefined} role="slider" aria-label={text('Clip start','بداية المقطع')} aria-valuenow={start}/>
    <div className="lp-handle end" style={{left:pct(end)}} onPointerDown={ready?down('end'):undefined} role="slider" aria-label={text('Clip finish','نهاية المقطع')} aria-valuenow={end}/>
    <div className="lp-head" style={{left:pct(position)}}/>
    {hover!==null&&<span className="lp-hover" style={{left:pct(hover)}}>{clipClock(hover)}</span>}
   </div>
   <div className="lp-ticks">{ticks.map((t,i)=><span key={i} style={{left:pct(t)}}>{clipClock(t)}</span>)}</div>
  </div>

  <div className="lp-marks">
   <div className="lp-mark"><span className="lp-dot start"/><div><small>{text('Start','البداية')}</small><b dir="ltr">{clipClock(start)}</b></div>
    <button className="ghost compact" onClick={()=>nudge('start',-.1)} aria-label="-0.1s">‹</button><button className="ghost compact" onClick={()=>nudge('start',.1)} aria-label="+0.1s">›</button>
    <button className="secondary compact" disabled={!ready} onClick={markStart} title="I">{text('Set to playhead','ضبط عند المؤشر')} <kbd>I</kbd></button></div>
   <div className="lp-mark"><span className="lp-dot end"/><div><small>{text('Finish','النهاية')}</small><b dir="ltr">{clipClock(end)}</b></div>
    <button className="ghost compact" onClick={()=>nudge('end',-.1)} aria-label="-0.1s">‹</button><button className="ghost compact" onClick={()=>nudge('end',.1)} aria-label="+0.1s">›</button>
    <button className="secondary compact" disabled={!ready} onClick={markEnd} title="O">{text('Set to playhead','ضبط عند المؤشر')} <kbd>O</kbd></button></div>
  </div>
  <p className="lp-help">{text('Space play · I / O set start and finish · P play selection · ← → move 1s (Shift 5s) · , . step a frame · Z zoom. Only the selected part is downloaded when you export.','مسافة للتشغيل · I / O لضبط البداية والنهاية · P لتشغيل التحديد · ← → للتحرك ثانية (Shift خمس ثوانٍ) · Z للتكبير. عند التصدير يُنزَّل الجزء المحدد فقط.')}</p>
  <button className="ghost compact lp-fallback" disabled={fallbackDisabled} onClick={onFallback}>{text('Need frame-exact cuts? Download a preview copy','تحتاج قصاً دقيقاً بالإطار؟ نزّل نسخة معاينة')}</button>
 </div>
}
