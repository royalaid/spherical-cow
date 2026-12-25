# Builds a synthetic >=30k-file commit: six copies of the harbor tree under c0..c5.
import subprocess
R="/home/royal/.cache/cow-blood-spike/repos/large"
def g(*a,i=None): return subprocess.run(["git","-C",R,*a],input=i,capture_output=True,check=True).stdout.decode().strip()
t=g("rev-parse","HEAD^{tree}")
top=g("mktree",i="".join(f"040000 tree {t}\tc{n}\n" for n in range(6)).encode())
c=g("-c","user.name=bench","-c","user.email=bench@example.invalid","commit-tree",top,"-m","synthetic large tree")
g("reset","-q","--hard",c)
print(c,g("ls-files").count("\n")+1)
