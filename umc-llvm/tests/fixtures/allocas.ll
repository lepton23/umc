; -O0 style: %i and %acc are promotable allocas (register-held), %buf escapes via GEP so stays on the heap
; sum of i*i for i in 0..4 = 14, plus buf[1] = 16 -> returns 30

define i32 @main() {
entry:
  %i = alloca i32
  %acc = alloca i32
  %buf = alloca [2 x i32]
  store i32 0, ptr %i
  store i32 0, ptr %acc
  %slot = getelementptr inbounds [2 x i32], ptr %buf, i64 0, i64 1
  store i32 16, ptr %slot
  br label %loop
loop:
  %iv = load i32, ptr %i
  %sq = mul nsw i32 %iv, %iv
  %a = load i32, ptr %acc
  %a.next = add nsw i32 %a, %sq
  store i32 %a.next, ptr %acc
  %iv.next = add nsw i32 %iv, 1
  store i32 %iv.next, ptr %i
  %c = icmp slt i32 %iv.next, 4
  br i1 %c, label %loop, label %exit
exit:
  %r = load i32, ptr %acc
  %b = load i32, ptr %slot
  %s = add nsw i32 %r, %b
  ret i32 %s
}
