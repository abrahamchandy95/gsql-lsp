if exists('b:did_ftplugin')
  finish
endif
let b:did_ftplugin = 1

setlocal commentstring=//\ %s
setlocal comments=s1:/*,mb:*,ex:*/,://,:#

" With a 'textwidth', typing past it breaks only a line that holds nothing but a
" comment, and the new line starts with the same comment marker and indent. Code is
" not broken, nor a comment after code: the words moved to the next line would be
" read as code.
setlocal formatoptions-=t formatoptions+=cq

" The GSQL Style Guide: indent the body of a block by 4 spaces, with spaces instead of
" tabs. Change it in after/ftplugin/gsql.vim.
setlocal shiftwidth=4 softtabstop=4 expandtab

let b:undo_ftplugin = 'setlocal commentstring< comments< formatoptions< shiftwidth< softtabstop< expandtab<'
