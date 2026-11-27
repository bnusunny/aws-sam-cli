from jinja2.ext import Extension

class Upper(Extension):
    def __init__(self, environment):
        super().__init__(environment)
        environment.filters['upper2'] = lambda s: s.upper()
