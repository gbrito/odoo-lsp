class Foo(Model):
    _name = "foo"

    bar = fields.Char()

    def method(self):
        self.bar
        #     ^complete bar
