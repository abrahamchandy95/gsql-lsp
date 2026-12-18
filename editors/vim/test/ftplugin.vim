
" Checks ftplugin/gsql.vim:  vim -N -u NONE -es -S editors/vim/test/ftplugin.vim
set nocompatible
let &rtp = expand('<sfile>:p:h:h') . ',' . &rtp
filetype plugin on
" Vim's default 'formatoptions', whose `t` wraps any text at 'textwidth'.
set formatoptions=tcq
let failures = 0
function! s:Check(condition, message) abort
  if !a:condition
    let g:failures += 1
    echomsg 'FAIL ' . a:message
  endif
endfunction

let s:query = [
  \ 'CREATE QUERY q() {',
  \ '    OrAccum @local_tier1; // this part has a',
  \ '    // the TDMs of the lanes, read for the',
  \ '    # a hash comment that goes on',
  \ '    SetAccum<STRING> @@a, @@b;',
  \ '}',
  \ ]
" `text` typed at the end of line `line` of the query, past a 'textwidth' of 50.
function! s:Typed(line, text) abort
  enew!
  setfiletype gsql
  setlocal textwidth=50
  call setline(1, s:query)
  execute 'normal! ' . a:line . 'GA' . a:text . "\<Esc>"
  return getline(1, '$')
endfunction

" Code and a comment after code stay on their line: the moved words would be code.
let s:lines = s:Typed(2, ' SITE_TIER1_PART edge at the site of its GB')
call s:Check(&l:commentstring ==# '// %s' && &l:formatoptions ==# 'cq', 'the ftplugin ran: ' . &l:formatoptions)
call s:Check(s:lines[1] ==# '    OrAccum @local_tier1; // this part has a SITE_TIER1_PART edge at the site of its GB' && len(s:lines) == 6,
  \ 'a comment after code is not broken: ' . string(s:lines))
let s:lines = s:Typed(5, ' SetAccum<STRING> @@part_to_child_edge_type;')
call s:Check(s:lines[4] ==# '    SetAccum<STRING> @@a, @@b; SetAccum<STRING> @@part_to_child_edge_type;' && len(s:lines) == 6,
  \ 'code is not broken: ' . string(s:lines))
" A line that holds nothing but a comment goes on under the same marker and indent.
let s:lines = s:Typed(3, ' program: the Mfg TDM of each line type at the site')
call s:Check(s:lines[2:4] ==# ['    // the TDMs of the lanes, read for the', '    // program: the Mfg TDM of each line type at', '    // the site'],
  \ 'a comment line wraps under `//`: ' . string(s:lines))
let s:lines = s:Typed(4, ' and on past the text width of fifty')
call s:Check(s:lines[3:4] ==# ['    # a hash comment that goes on and on past the', '    # text width of fifty'],
  \ 'a `#` comment line wraps under `#`: ' . string(s:lines))
" Another filetype runs b:undo_ftplugin, which restores the options.
set filetype=gsqlnone
call s:Check(&l:formatoptions ==# 'tcq', 'b:undo_ftplugin restores formatoptions: ' . &l:formatoptions)

echomsg failures ? failures . ' check(s) failed' : 'all checks passed'
" Vim in -es mode prints nothing, so write the messages out.
call writefile(split(execute('messages'), "\n"), empty($VIM_TEST_OUT) ? '/dev/stdout' : $VIM_TEST_OUT)
execute failures ? 'cquit!' : 'qall!'
