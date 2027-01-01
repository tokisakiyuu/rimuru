function __fish_ru_complete
    set -l words (commandline --current-process --tokenize --cut-at-cursor)
    set -q words[1]; or return
    RIMURU_COMPLETE=fish command $words[1] -- $words (commandline --current-token)
end

complete --command ru --exclusive --keep-order --arguments '(__fish_ru_complete)'
