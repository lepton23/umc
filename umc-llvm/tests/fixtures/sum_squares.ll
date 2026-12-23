; main fills a[i] = i+1 for i in 0..4, returns (int)dot(a, 4) where dot sums squares: 1+4+9+16 = 30
; Exercises phis (incl. a loop-carried swap), critical-edge trampolines, GEPs, calls, casts, malloc/free

define double @dot(ptr %a, i32 %n) {
entry:
  br label %loop
loop:
  %i = phi i32 [ 0, %entry ], [ %i.next, %loop ]
  %acc = phi double [ 0.0, %entry ], [ %acc.next, %loop ]
  ; %p and %q swap every iteration: phis reading phis of the same block
  %p = phi i32 [ 1, %entry ], [ %q, %loop ]
  %q = phi i32 [ 2, %entry ], [ %p, %loop ]
  %idx = sext i32 %i to i64
  %ptr = getelementptr inbounds double, ptr %a, i64 %idx
  %x = load double, ptr %ptr
  %acc.next = call double @llvm.fmuladd.f64(double %x, double %x, double %acc)
  %i.next = add nsw i32 %i, 1
  %c = icmp slt i32 %i.next, %n
  br i1 %c, label %loop, label %exit
exit:
  ; after 4 swaps %p is back to 1, so this adds 0
  %pf = sitofp i32 %p to double
  %adj = fsub double %pf, 1.0
  %r = fadd double %acc.next, %adj
  ret double %r
}

define i32 @main() {
entry:
  %a = call ptr @malloc(i64 32)
  br label %init
init:
  %i = phi i64 [ 0, %entry ], [ %i.next, %init ]
  %i.next = add i64 %i, 1
  %v = sitofp i64 %i.next to double
  %ptr = getelementptr inbounds [4 x double], ptr %a, i64 0, i64 %i
  store double %v, ptr %ptr
  %c = icmp ult i64 %i.next, 4
  br i1 %c, label %init, label %done
done:
  %s = call double @dot(ptr %a, i32 4)
  call void @free(ptr %a)
  %r = fptosi double %s to i32
  ret i32 %r
}

declare ptr @malloc(i64)
declare void @free(ptr)
declare double @llvm.fmuladd.f64(double, double, double)
