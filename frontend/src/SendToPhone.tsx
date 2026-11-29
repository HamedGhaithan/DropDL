import {useEffect,useRef,useState} from 'react'
import {request,sendToPhone} from './api'
import {Language} from './i18n'

// "Send to phone": straight over Wi-Fi to a phone running LocalSend (AirDrop-style, accepted on the phone and
// saved to its gallery or files), or into the Phone Link inbox for the DropDL phone app. Nothing is downloaded
// again and nothing goes through the internet.

type Device={id:string;alias:string;model?:string;type?:string;ip:string}
type Transfer={id:string;device:string;name:string;size:number;sent:number;status:'waiting'|'sending'|'done'|'failed'|'declined'|'cancelled';error?:string|null}

const size=(n:number)=>n>=1073741824?`${(n/1073741824).toFixed(2)} GB`:n>=1048576?`${(n/1048576).toFixed(1)} MB`:`${Math.max(1,Math.round(n/1024))} KB`

export default function SendToPhone({target,lang,onMessage}:{target:{job_id?:string;media_id?:string};lang:Language;onMessage:(text:string)=>void}){
 const L=(en:string,ar:string)=>lang==='ar'?ar:en
 const [open,setOpen]=useState(false)
 const [devices,setDevices]=useState<Device[]|null>(null)
 const [searching,setSearching]=useState(false)
 const [error,setError]=useState('')
 const [transfer,setTransfer]=useState<Transfer|null>(null)
 const box=useRef<HTMLDivElement>(null)

 async function search(){
  setSearching(true);setError('')
  try{setDevices((await request<{devices:Device[]}>('/api/localsend/devices',undefined,40000)).devices)}
  catch(e){setError(e instanceof Error?e.message:String(e));setDevices([])}
  finally{setSearching(false)}
 }
 useEffect(()=>{if(open&&devices===null&&!searching)void search()},[open])
 useEffect(()=>{
  if(!open)return
  const close=(e:MouseEvent)=>{if(box.current&&!box.current.contains(e.target as Node)&&!(transfer&&['waiting','sending'].includes(transfer.status)))setOpen(false)}
  const key=(e:KeyboardEvent)=>{if(e.key==='Escape')setOpen(false)}
  document.addEventListener('mousedown',close);document.addEventListener('keydown',key)
  return()=>{document.removeEventListener('mousedown',close);document.removeEventListener('keydown',key)}
 },[open,transfer])
 // Follow the transfer until it ends.
 useEffect(()=>{
  if(!transfer||!['waiting','sending'].includes(transfer.status))return
  const id=window.setInterval(async()=>{
   try{const all=(await request<{transfers:Transfer[]}>('/api/localsend/transfers')).transfers;const now=all.find(t=>t.id===transfer.id);if(now)setTransfer(now)}catch{}
  },500)
  return()=>window.clearInterval(id)
 },[transfer?.id,transfer?.status])

 async function sendTo(device:Device){
  setError('')
  try{
   const {transfer:id}=await request<{transfer:string}>('/api/localsend/send',{device:device.id,...target})
   setTransfer({id,device:device.alias,name:'',size:0,sent:0,status:'waiting'})
  }catch(e){setError(e instanceof Error?e.message:String(e))}
 }
 async function toInbox(){
  try{const r=await sendToPhone(target);onMessage(r.devices?L('Sent. It is waiting on your phone under Activity.','تم الإرسال. ينتظرك على الهاتف في «النشاط».'):L('Saved for your phone. Pair one in Connect to pick it up.','حُفظ لهاتفك. اربط هاتفًا من «اتصال» لاستلامه.'));setOpen(false)}
  catch(e){setError(e instanceof Error?e.message:String(e))}
 }

 const busy=transfer&&['waiting','sending'].includes(transfer.status)
 const percent=transfer&&transfer.size?Math.min(100,transfer.sent/transfer.size*100):0
 return <div className="send-phone" ref={box}>
  <button className="secondary" aria-expanded={open} onClick={()=>setOpen(!open)}>
   <svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><rect x="7" y="2.5" width="10" height="19" rx="2.2"/><path d="M12 7.5v7"/><path d="m9 11.5 3 3 3-3"/></svg>
   {L('Send to phone','أرسل إلى الهاتف')}
  </button>
  {open&&<div className="send-phone-panel" role="dialog" aria-label={L('Send to phone','أرسل إلى الهاتف')}>
   {transfer?<div className="sp-transfer">
     <strong>{transfer.status==='waiting'?L(`Accept on ${transfer.device}…`,`اقبل على ${transfer.device}…`)
      :transfer.status==='sending'?L(`Sending to ${transfer.device}`,`يُرسل إلى ${transfer.device}`)
      :transfer.status==='done'?L(`Saved on ${transfer.device}`,`حُفظ على ${transfer.device}`)
      :transfer.status==='cancelled'?L('Cancelled','أُلغي')
      :L('Not sent','لم يُرسل')}</strong>
     {transfer.status==='waiting'&&<span className="muted">{L('LocalSend on the phone is asking to accept the file.','يطلب LocalSend على الهاتف قبول الملف.')}</span>}
     {(transfer.status==='sending'||transfer.status==='done')&&<><div className="sp-bar"><i style={{width:`${transfer.status==='done'?100:percent}%`}}/></div>
      <span className="muted" dir="ltr">{size(transfer.status==='done'?transfer.size:transfer.sent)} / {size(transfer.size)} · {L('over Wi-Fi','عبر Wi-Fi')}</span></>}
     {transfer.error&&<span className="job-error">{transfer.error}</span>}
     <div className="button-row">
      {busy?<button className="ghost compact" onClick={()=>void request(`/api/localsend/transfers/${transfer.id}/cancel`,{})}>{L('Cancel','إلغاء')}</button>
       :<button className="ghost compact" onClick={()=>setTransfer(null)}>{L('Send again','إرسال مرة أخرى')}</button>}
     </div>
    </div>:<>
    <div className="sp-head"><strong>{L('Nearby phones (LocalSend)','هواتف قريبة (LocalSend)')}</strong>
     <button className="ghost compact" disabled={searching} onClick={()=>void search()}>{searching?L('Searching…','جارٍ البحث…'):L('Search again','ابحث مجددًا')}</button></div>
    {searching&&!devices?.length&&<p className="muted sp-note"><span className="lp-spinner sp-spin"/>{L('Looking for phones with LocalSend open on this Wi-Fi…','البحث عن هواتف يعمل عليها LocalSend على هذه الشبكة…')}</p>}
    {devices&&devices.length>0&&<ul className="sp-list">{devices.map(d=><li key={d.id}><button onClick={()=>void sendTo(d)}>
     <svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" strokeWidth="2"><rect x="7" y="2.5" width="10" height="19" rx="2.2"/><path d="M11 18.5h2"/></svg>
     <span><b>{d.alias}</b><small>{[d.model,d.ip].filter(Boolean).join(' · ')}</small></span></button></li>)}</ul>}
    {!searching&&devices&&devices.length===0&&<p className="muted sp-note">{L('No phone found. Open the free LocalSend app on your phone (same Wi-Fi), then search again. Turn on “Quick save” in LocalSend to skip the accept step.','لم يُعثر على هاتف. افتح تطبيق LocalSend المجاني على هاتفك (نفس الشبكة) ثم ابحث مجددًا. فعّل «الحفظ السريع» في LocalSend لتخطي خطوة القبول.')}</p>}
    {error&&<p className="job-error sp-note">{error}</p>}
    <div className="sp-divider"/>
    <button className="sp-inbox" onClick={()=>void toInbox()}><b>{L('Phone Link inbox','صندوق Phone Link')}</b><small>{L('Pick it up later in the DropDL phone app','استلمه لاحقًا من تطبيق DropDL على الهاتف')}</small></button>
   </>}
  </div>}
 </div>
}
