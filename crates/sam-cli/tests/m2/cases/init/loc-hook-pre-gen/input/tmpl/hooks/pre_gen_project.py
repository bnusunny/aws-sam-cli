import os
open(os.path.join(os.environ.get('M2_HOOK_DIR', '.'), 'hook-ran.txt'), 'w').write('ran in ' + os.path.basename(os.getcwd()))
