// Use the same Office command bar as Writer, Calc and Slides. The Rust tab
// owns document state and validates each operation against its id and page.
function pdfCommands(panel) {
    const host = panel.querySelector('.pdf-command-host');
    let state, bar, controller, mode = 'select', note;
    const button = cls => panel.querySelector('.' + cls);
    function send(action, data = {}) {
        const bridge = button('pdf-action');
        bridge.value = JSON.stringify({id: state.id, page: state.page, action, ...data});
        bridge.dispatchEvent(new Event('input', {bubbles:true}));
        bridge.value = '';
    }
    function choose(tool) {
        note?.remove();
        button('pdf-note-anchor')?.remove();
        note = null;
        mode = tool;
        panel.dataset.tool = mode;
        bar?.refresh();
    }
    function mount() {
        controller?.abort();
        controller = new AbortController();
        const root = document.createElement('div');
        host.replaceChildren(root);
        const actions = {};
        const loaded = () => state.loaded;
        const ready = () => state.ready;
        function add(id, en, zh, enabled, shortcut, run, pressed) {
            actions[id] = {label:[en,zh],enabled,shortcut,run:run || (()=>send(id)),pressed,
                className:'pdf-'+(id==='save_as'?'copy':id)};
        }
        add('open','Open Office document','打开 Office 文档',null,'Ctrl+O');
        const via = (id, en, zh, cls, key) => add(id,en,zh,()=> !button(cls).disabled,key,()=>button(cls).click());
        via('previous','Previous page','上一页','viewer-previous');
        via('next','Next page','下一页','viewer-next');
        via('zoom_in','Zoom in','放大','viewer-in','Ctrl++');
        via('zoom_out','Zoom out','缩小','viewer-out','Ctrl+-');
        via('fullscreen','Toggle fullscreen','切换全屏','viewer-fullscreen');
        for(const [id,en,zh] of [['fit','Fit page','适应整页'],['width','Fit width','适应宽度']]) {
            add(id,en,zh,loaded,id==='fit'?'Ctrl+0':null,()=>panel.dispatchEvent(new CustomEvent('pdf-fit-mode',{detail:id})));
        }
        actions.fit.icon='fit_page';
        if(state.editable) {
            add('save','Save','保存',()=>ready()&&state.dirty,'Ctrl+S');
            add('save_as','Save as…','另存为…',ready,'Ctrl+Shift+S');
            add('undo','Undo','撤销',()=>ready()&&state.undo,'Ctrl+Z');
            add('redo','Redo','重做',()=>ready()&&state.redo,'Ctrl+Y');
            add('left','Rotate left','向左旋转',ready);
            add('right','Rotate right','向右旋转',ready);
            add('earlier','Move earlier','前移一页',()=>ready()&&state.page>1);
            add('later','Move later','后移一页',()=>ready()&&state.page<state.total);
            add('delete','Delete page','删除页面',()=>ready()&&state.total>1);
            for(const [id,en,zh] of [['select','Select text','选择文字'],['highlight','Highlight','高亮'],['text','Add text','添加文字']])
                add(id,en,zh,ready,null,()=>choose(id===mode?'select':id),()=>mode===id);
        }
        bar=window.SyntraOffice.mount({
            root,kind:'pdf',zh:state.zh,menus:JSON.parse(button('pdf-menus').textContent),actions,
            groups:[['open','save','save_as'],['undo','redo'],['select','highlight','text'],
                ['left','right','earlier','later','delete'],['fit','width']],
            signal:controller.signal,active:e=>!e.defaultPrevented && !!panel.closest('.desktop-window.active:not(.hidden)') &&
                !document.querySelector('[role=dialog]:not(.hidden)') && !e.target.closest('input,textarea,[contenteditable]')
        });
    }
    function sync() {
        const next = JSON.parse(button('pdf-state').textContent);
        const rebuild = !state || state.zh!==next.zh || state.editable!==next.editable;
        if (rebuild || next.id!==state.id) choose('select');
        else if (note && !note.isConnected) choose('select');
        else if (note && next.ready && note.dataset.pending) {
            delete note.dataset.pending;
            note.updatePosition();
        }
        state=next;
        if(rebuild) mount();
        bar.refresh();
    }
    function place(sheet,coords) {
        if(!state.ready || !state.editable) return;
        if(mode==='highlight') { send('highlight',{coords}); return; }
        if(mode!=='text') return;
        if (note?.isConnected) {
            note.move(coords);
            return;
        }
        const zh=state.zh;
        const anchor=document.createElement('div');
        anchor.className='pdf-note-anchor';
        sheet.append(anchor);
        const pop=document.createElement('div');
        pop.className='pdf-note';
        const field=document.createElement('textarea');
        field.rows=1;
        field.className='pdf-note-text';
        field.maxLength=8192;
        field.placeholder=zh?'输入文字…':'Type here…';
        field.setAttribute('aria-label',zh?'批注文字':'Annotation text');
        const options=document.createElement('div');
        options.className='pdf-note-options';
        const size=document.createElement('select');
        size.setAttribute('aria-label',zh?'字号':'Font size');
        for (const n of [8,10,12,14,16,18,20,24,28,32,36,48,60,72])
            size.add(new Option(n+' pt',n,false,n===14));
        const color=document.createElement('input');
        color.type='color';
        color.value='#1a2638';
        color.setAttribute('aria-label',zh?'文字颜色':'Text color');
        const control=(name,icon,run)=>{
            const b=document.createElement('button');
            b.type='button';
            b.title=name;
            b.setAttribute('aria-label',name);
            b.textContent=icon;
            b.onclick=run;
            return b;
        };
        function commit(){
            if (!field.value.trim()) {field.focus();return;}
            if (pop.dataset.pending || !state.ready) return;
            pop.dataset.pending='true';
            apply.disabled=true;
            send('text',{coords,text:field.value,size:Number(size.value),color:color.value.slice(1).match(/../g).map(hex=>parseInt(hex,16)/255)});
        }
        const cancel=control(zh?'取消':'Cancel','×',()=>choose('select'));
        const apply=control(zh?'应用文字':'Apply text','✓',commit);
        apply.className='pdf-note-apply';
        options.append(color,size,cancel,apply);
        pop.append(field,options);
        note=pop;
        sheet.append(pop);
        function layout() {
            const [x,y]=coords;
            anchor.style.left=x*100+'%';
            anchor.style.top=y*100+'%';
            const scale=sheet.clientWidth*4/3/Number(sheet.querySelector('.pdf-page-width').textContent);
            const px=Number(size.value)*scale;
            field.style.fontSize=Math.max(11,px)+'px';
            field.style.color=color.value;
            field.style.height='auto';
            field.style.height=Math.min(160,field.scrollHeight+2)+'px';
            pop.style.left=Math.max(0,Math.min(x*sheet.clientWidth-5,sheet.clientWidth-pop.offsetWidth))+'px';
            pop.style.top=Math.max(0,Math.min(y*sheet.clientHeight-Math.max(11,px)-4,sheet.clientHeight-pop.offsetHeight))+'px';
            apply.disabled=!!pop.dataset.pending || !field.value.trim();
        }
        pop.move=point=>{coords=point; layout(); field.focus();};
        pop.updatePosition=layout;
        field.oninput=size.onchange=color.oninput=layout;
        layout();
        field.focus();
        field.onkeydown=e=>{
            if(e.key==='Enter'&&!e.shiftKey&&!e.isComposing){e.preventDefault();commit();}
        };
    }
    panel.addEventListener('keydown',e=>{
        if(e.key==='Escape'&&!e.isComposing&&mode!=='select'){
            e.preventDefault(); e.stopPropagation(); choose('select');
        }
    });
    return {sync,place,layout:()=>note?.updatePosition(),dispose:()=>controller?.abort()};
}
