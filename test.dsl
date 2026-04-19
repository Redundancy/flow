glob("src") | read_lines | filter { .size > 0 }
