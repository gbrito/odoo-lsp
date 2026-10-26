class Unrelated(models.Model):
    _name = "ref.unrelated"

    amount = fields.Float()

    def _compute_total(self):
        return self.amount
